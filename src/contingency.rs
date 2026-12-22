//! Bracket and OCO groups, linked by the OMS.
//!
//! `order_state.parent_order_id` links a group and `contingency` names its kind.
//! A leg with a parent and no `contingency` is a roll leg (rolls.rs) and is not touched here.
//!
//! Bracket: the entry is the parent. Its two exit legs are held `armed` with
//! `release_on_fill = true`. A held leg is not working exposure and is not seen by the stop watcher.
//! When the entry is closed, a filled quantity releases the legs, sized to it. Nothing filled cancels them.
//! OCO: the first order is the anchor, the second has the anchor as parent.
//!
//! A fill on one leg cancels its siblings in the transaction that books the fill.
//! A sibling at a venue cannot be cancelled in that transaction: the venue cancel
//! is asked for after the commit, and a late fill on it is booked and alerted.

use sqlx::Row;
use uuid::Uuid;

use crate::alerts;
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::domain::orders::aggregate::{EventMetadata, OrderAggregate};
use crate::domain::orders::commands::{ArmOrder, OrderCommand, ReleaseLeg, SubmitOrder};
use crate::domain::orders::state::{OrderAggregateState, OrderSide, OrderType, TimeInForce};
use crate::event_bus::{publish_appended, EventBus};
use crate::event_store::{AppendResult, NewOrderEvent, OrderEventStore};
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::handlers::{
    domain_event_to_new_event, internal, map_rejection_to_api_error, ApiError, SubmitOrderRequest,
};
use crate::order_entry::{
    cancel_locally, insert_order_state, placement, state_from_row, submitted_order, Link, Origin,
    Placement, STATE_COLUMNS,
};

pub(crate) const BRACKET: &str = "bracket";
pub(crate) const OCO: &str = "oco";
const ACTOR: &str = "contingency";
const TERMINAL: &str = "('filled', 'canceled', 'rejected', 'expired')";

pub type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The prices of the two exit legs of a bracket.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Exits {
    pub take_profit: f64,
    pub stop_loss: f64,
    pub stop_limit: Option<f64>,
}

impl Exits {
    pub(crate) fn stop_type(&self) -> OrderType {
        if self.stop_limit.is_some() {
            OrderType::StopLimit
        } else {
            OrderType::Stop
        }
    }
}

/// A leg to cancel after the commit. `needs_venue_cancel`: the order is at a venue,
/// so the cancel goes there and the venue's report closes it.
#[derive(Debug, Clone)]
pub struct SiblingCancel {
    pub order_id: Uuid,
    pub needs_venue_cancel: bool,
}

/// What a booking transaction leaves to do after its commit.
#[derive(Default)]
pub(crate) struct Followup {
    cancels: Vec<SiblingCancel>,
    released: Vec<Uuid>,
    /// Legs cancelled in the transaction: their events publish after the commit.
    events: Vec<(Uuid, Vec<NewOrderEvent>, AppendResult)>,
    alert: Option<alerts::NewAlert>,
    /// A released stop is held by the OMS: the stop watcher takes it.
    poke_stops: bool,
    /// The order is terminal: a block order may be ready to allocate.
    poke_alloc: bool,
}

/// The work for `after_commit`, as the event bus carries it.
#[derive(Clone, Debug)]
pub struct Work {
    pub cancels: Vec<SiblingCancel>,
    pub released: Vec<Uuid>,
}

impl Followup {
    /// Call after the booking transaction has committed.
    pub(crate) async fn send(self, pool: &sqlx::PgPool, bus: &EventBus) {
        for (order_id, events, appended) in &self.events {
            publish_appended(bus, *order_id, events, appended);
        }
        if let Some(alert) = self.alert {
            let dedupe = alert.dedupe_key.clone();
            if let Err(e) = alerts::raise(pool, alert).await {
                tracing::error!(%dedupe, error = %e, "cannot raise the double fill alert");
            }
        }
        if self.poke_stops {
            bus.stop_poke().poke();
        }
        if self.poke_alloc {
            bus.alloc_poke().poke();
        }
        if !self.cancels.is_empty() || !self.released.is_empty() {
            bus.publish_contingency(Work {
                cancels: self.cancels,
                released: self.released,
            });
        }
    }
}

/// Everything a booking leaves for its group, in the booking's transaction.
/// `filled`: the booking contained a fill. `order`: the order's state after it.
pub(crate) async fn on_booked(
    tx: &mut sqlx::PgConnection,
    order: &OrderAggregateState,
    filled: bool,
) -> Result<Followup, Failure> {
    let mut out = Followup { poke_alloc: order.status.is_terminal(), ..Default::default() };
    if order.cum_qty > 0.0 {
        // The venue holds the exits of a native bracket. From the entry's first fill they are live.
        sqlx::query(
            "UPDATE order_state SET release_on_fill = false \
             WHERE parent_order_id = $1 AND contingency = 'bracket' AND native_group AND release_on_fill",
        )
        .bind(Uuid::parse_str(&order.order_id)?)
        .execute(&mut *tx)
        .await?;
    }
    if filled {
        cancel_siblings_in(tx, order, &mut out).await?;
    }
    if order.status.is_terminal() {
        release_children_in(tx, order, &mut out).await?;
    }
    Ok(out)
}

/// Locks the group of an order, itself included, in order id order.
/// A booking calls this first. Two legs that fill at once then queue for each other's rows
/// before they take any other lock (the position's), so they cannot wait on each other in a cycle.
pub(crate) async fn lock_group(
    tx: &mut sqlx::PgConnection,
    order_id: Uuid,
) -> Result<(), sqlx::Error> {
    // An algo child: its parent first, as `place_slice` takes them.
    sqlx::query(
        "SELECT p.order_id FROM order_state me JOIN order_state p ON p.order_id = me.parent_order_id \
         WHERE me.order_id = $1 AND me.contingency = 'algo' FOR UPDATE OF p",
    )
    .bind(order_id)
    .execute(&mut *tx)
    .await?;
    // An algo parent: its own row first, then its children below.
    sqlx::query(
        "SELECT order_id FROM order_state WHERE order_id = $1 \
         AND EXISTS (SELECT 1 FROM order_state c WHERE c.parent_order_id = $1 AND c.contingency = 'algo') FOR UPDATE",
    )
    .bind(order_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "SELECT o.order_id FROM order_state o JOIN order_state me ON me.order_id = $1 \
         WHERE o.order_id = me.order_id \
            OR (me.contingency = 'bracket' AND o.contingency = 'bracket' AND o.parent_order_id = me.parent_order_id) \
            OR (me.contingency = 'oco' AND o.contingency = 'oco' AND (o.order_id = me.parent_order_id OR o.parent_order_id = me.order_id)) \
            OR (o.parent_order_id = me.order_id AND o.contingency IS NOT NULL) \
         ORDER BY o.order_id FOR UPDATE OF o",
    )
    .bind(order_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// The other legs of the group of `filled`. Each open one is cancelled here when the OMS holds it,
/// else marked for a venue cancel. A group the venue holds is not cancelled here: the venue does it. Rows are locked in order id order.
/// A leg that has filled already is a double fill: it is alerted.
pub(crate) async fn cancel_siblings_in(
    tx: &mut sqlx::PgConnection,
    filled: &OrderAggregateState,
    out: &mut Followup,
) -> Result<(), Failure> {
    let id = Uuid::parse_str(&filled.order_id)?;
    let (parent, kind, native): (Option<Uuid>, Option<String>, bool) =
        sqlx::query_as("SELECT parent_order_id, contingency, native_group FROM order_state WHERE order_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    // An algo child has no sibling: the scheduler fills the gap, not a cancel.
    let Some(kind) = kind.filter(|k| k != "algo") else { return Ok(()) };
    let group = match kind.as_str() {
        BRACKET => "parent_order_id = $2 AND order_id <> $1",
        _ => "(order_id = $2 OR parent_order_id = $1)",
    };
    let rows = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS}, external_order_id FROM order_state \
         WHERE contingency = $3 AND {group} ORDER BY order_id FOR UPDATE"
    ))
    .bind(id)
    .bind(parent)
    .bind(&kind)
    .fetch_all(&mut *tx)
    .await?;
    for row in &rows {
        let sibling = state_from_row(row).map_err(|e| e.message)?;
        let sibling_id = Uuid::parse_str(&sibling.order_id)?;
        if sibling.cum_qty > 0.0 && out.alert.is_none() {
            out.alert = Some(alerts::NewAlert {
                kind: alerts::OCO_DOUBLE_FILL,
                portfolio_id: Uuid::parse_str(&filled.portfolio_id)?,
                instrument_id: filled.instrument_id.parse().ok(),
                dedupe_key: format!("oco_double_fill:{id}"),
                payload: serde_json::json!({ "order_id": id, "other_order_id": sibling_id }),
            });
        }
        // The venue holds the group and cancels the sibling itself. Its report closes the row.
        if sibling.status.is_terminal() || native {
            continue;
        }
        if row.get::<Option<String>, _>("external_order_id").is_some() {
            out.cancels.push(SiblingCancel {
                order_id: sibling_id,
                needs_venue_cancel: true,
            });
            continue;
        }
        let (events, appended) = cancel_locally(tx, sibling, Some("sibling filled".into()), ACTOR)
            .await
            .map_err(|e| e.message)?;
        out.events.push((sibling_id, events, appended));
        out.cancels.push(SiblingCancel {
            order_id: sibling_id,
            needs_venue_cancel: false,
        });
    }
    Ok(())
}

/// The held exit legs of a closed entry. With a fill they are sized to it and released:
/// a limit or native stop leg goes to the venue after the commit, a synthetic stop stays held
/// and the stop watcher takes it. With no fill they are cancelled.
pub(crate) async fn release_children_in(
    tx: &mut sqlx::PgConnection,
    entry: &OrderAggregateState,
    out: &mut Followup,
) -> Result<(), Failure> {
    let entry_id = Uuid::parse_str(&entry.order_id)?;
    let rows = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS}, (SELECT broker_code FROM broker_connection WHERE code = broker_connection_code) AS broker_code \
         FROM order_state WHERE parent_order_id = $1 AND contingency = 'bracket' AND release_on_fill AND status = 'armed' \
         ORDER BY order_id FOR UPDATE"
    ))
    .bind(entry_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in &rows {
        let leg = state_from_row(row).map_err(|e| e.message)?;
        let leg_id = Uuid::parse_str(&leg.order_id)?;
        if entry.cum_qty <= 0.0 {
            let (events, appended) =
                cancel_locally(tx, leg, Some("entry closed with no fill".into()), ACTOR)
                    .await
                    .map_err(|e| e.message)?;
            out.events.push((leg_id, events, appended));
            continue;
        }
        let broker_code: Option<String> = row.get("broker_code");
        let hold = leg.order_type != OrderType::Limit
            && placement(broker_code.as_deref().unwrap_or_default(), leg.order_type)
                == Placement::Synthetic;
        let metadata = EventMetadata {
            event_id: Uuid::new_v4().to_string(),
            timestamp: chrono::Utc::now(),
            actor: ACTOR.into(),
            occurred_at: None,
        };
        let events = OrderAggregate::from_state(leg.clone())
            .decide(
                OrderCommand::ReleaseLeg(ReleaseLeg {
                    order_id: leg.order_id.clone(),
                    quantity: entry.cum_qty,
                    hold,
                }),
                metadata,
            )
            .map_err(|r| r.message)?;
        let mut applied = OrderAggregate::from_state(leg.clone());
        for e in &events {
            applied
                .apply(e)
                .map_err(|e| format!("apply failed: {e:?}"))?;
        }
        let after = applied.state.ok_or("missing state after release")?;
        let updated = sqlx::query(
            "UPDATE order_state SET status = $2, original_qty = $3, leaves_qty = $3, synthetic = $4, release_on_fill = false, \
             version = $5, updated_at = now() WHERE order_id = $1 AND version = $6",
        )
        .bind(leg_id)
        .bind(after.status.as_str())
        .bind(after.original_qty)
        .bind(after.synthetic)
        .bind(after.version)
        .bind(leg.version)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(format!("exit leg {leg_id} changed under the release").into());
        }
        let new_events = events
            .iter()
            .map(domain_event_to_new_event)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.message)?;
        let appended = OrderEventStore::append_on(tx, leg_id, leg.version, &new_events)
            .await
            .map_err(|e| format!("event store error: {e:?}"))?;
        out.events.push((leg_id, new_events, appended));
        if hold {
            out.poke_stops = true;
        } else {
            out.released.push(leg_id);
        }
    }
    Ok(())
}

/// The work after a booking's commit: cancels of siblings, and sends of released legs.
/// A cancel marked `needs_venue_cancel: false` was done in the transaction and is skipped here.
pub async fn after_commit(state: &AppState, cancels: Vec<SiblingCancel>, released: Vec<Uuid>) {
    for cancel in cancels.into_iter().filter(|c| c.needs_venue_cancel) {
        let Some(auth) = system_auth(state, cancel.order_id).await else {
            continue;
        };
        let done = tokio::time::timeout(
            VENUE_TIMEOUT,
            crate::order_entry::cancel_one(
                state,
                &auth,
                cancel.order_id,
                Some("sibling filled".into()),
            ),
        )
        .await;
        match done {
            Ok(Ok(_)) => {}
            // Closed meanwhile: nothing left to cancel.
            Ok(Err(e)) if e.status == axum::http::StatusCode::UNPROCESSABLE_ENTITY => {}
            Ok(Err(e)) => {
                tracing::error!(order_id = %cancel.order_id, error = %e.message, "sibling cancel failed")
            }
            Err(_) => tracing::error!(order_id = %cancel.order_id, "sibling cancel timed out"),
        }
    }
    for id in released {
        match tokio::time::timeout(VENUE_TIMEOUT, crate::order_entry::route_released(state, id))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::error!(order_id = %id, error = %e.message, "released exit leg not sent")
            }
            Err(_) => tracing::error!(order_id = %id, "released exit leg send timed out"),
        }
    }
}

/// An auth for the OMS acting on an order for its owner.
async fn system_auth(state: &AppState, order_id: Uuid) -> Option<AuthContext> {
    let principal: Option<Uuid> =
        sqlx::query_scalar("SELECT principal_id FROM order_state WHERE order_id = $1")
            .bind(order_id)
            .fetch_optional(state.pool())
            .await
            .ok()
            .flatten();
    principal.map(|p| AuthContext {
        principal_id: p,
        principal_code: ACTOR.to_string(),
        auth_method: crate::auth::AuthMethod::ApiKey,
        mfa: false,
    })
}

/// One venue call ends after this, so a hung venue cannot block the queue.
const VENUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs the work that bookings leave, and sweeps the database for work that was lost.
/// The sweep runs at boot, every 30 s and after a lag. It reads only the database, so a `Work` item
/// sent before this task subscribed, or dropped by a restart, is found by the boot sweep.
pub async fn supervise(state: AppState) {
    use tokio::sync::broadcast::error::RecvError;
    registry::register(&JOB);
    let mut rx = state.event_bus().subscribe_contingency();
    let mut tick = tokio::time::interval(SWEEP_EVERY);
    loop {
        tokio::select! {
            _ = tick.tick() => sweep_job(&state).await,
            got = rx.recv() => match got {
                Ok(work) => after_commit(&state, work.cancels, work.released).await,
                Err(RecvError::Lagged(n)) => {
                    tracing::error!(missed = n, "contingency work missed; the sweep follows");
                    sweep_job(&state).await;
                }
                Err(RecvError::Closed) => return,
            },
        }
    }
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "contingency_sweep",
    title: "OCO and bracket sweep",
    description: "Cancels orphaned OCO and bracket legs and sends released legs.",
    schedule: Schedule::Every(SWEEP_EVERY),
};

/// One sweep as a job pass.
async fn sweep_job(state: &AppState) {
    registry::run(JOB.name, || async { pass_of(sweep(state).await) }).await;
}

/// `(cancels, sends)` started by a sweep.
fn pass_of((cancelled, sent): (usize, usize)) -> Pass {
    if cancelled + sent == 0 {
        Pass::Idle
    } else {
        Pass::done(format!("{cancelled} cancel started, {sent} sent"))
    }
}

/// Finds work from the database and does it. Safe to repeat.
/// - An open leg whose sibling has filled is cancelled: at the venue when it is routed, else here.
///   (`cancel_one` does either; the flag only says "cancel it now".)
/// - A released leg that is `submitted` with no venue order is sent.
/// Returns how many cancels and sends it started.
pub async fn sweep(state: &AppState) -> (usize, usize) {
    let orphans: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT o.order_id FROM order_state o \
         WHERE o.contingency IS NOT NULL AND NOT o.release_on_fill AND NOT o.native_group AND o.status NOT IN {TERMINAL} AND EXISTS ( \
           SELECT 1 FROM order_state x WHERE x.contingency = o.contingency AND x.order_id <> o.order_id AND x.cum_qty > 0 AND ( \
             (o.contingency = 'bracket' AND x.parent_order_id = o.parent_order_id) \
             OR (o.contingency = 'oco' AND (x.order_id = o.parent_order_id OR x.parent_order_id = o.order_id)))) \
         ORDER BY o.order_id"
    ))
    .fetch_all(state.pool())
    .await
    .unwrap_or_default();
    let cancels: Vec<SiblingCancel> = orphans
        .into_iter()
        .map(|order_id| SiblingCancel {
            order_id,
            needs_venue_cancel: true,
        })
        .collect();
    let released: Vec<Uuid> = sqlx::query_scalar(
        "SELECT order_id FROM order_state WHERE contingency = 'bracket' AND NOT release_on_fill AND status = 'submitted' \
         AND external_order_id IS NULL AND NOT synthetic ORDER BY order_id",
    )
    .fetch_all(state.pool())
    .await
    .unwrap_or_default();
    let counts = (cancels.len(), released.len());
    after_commit(state, cancels, released).await;
    counts
}

/// The open partner of an OCO leg: the anchor of a second order, the second of an anchor.
/// With whether the venue holds the pair.
pub(crate) async fn oco_partners(
    pool: &sqlx::PgPool,
    order_id: Uuid,
) -> Result<Vec<(Uuid, bool)>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT order_id, native_group FROM order_state WHERE contingency = 'oco' AND order_id <> $1 AND status NOT IN {TERMINAL} \
         AND (order_id = (SELECT parent_order_id FROM order_state WHERE order_id = $1) OR parent_order_id = $1)"
    ))
    .bind(order_id)
    .fetch_all(pool)
    .await
}

/// Checks a bracket request and returns its exit prices.
/// Exit legs have the opposite side. The take-profit is on the profit side of the entry
/// and the stop-loss on the loss side. A limit entry is the reference; a market entry has none.
pub(crate) fn bracket_exits(
    req: &SubmitOrderRequest,
    take_profit: f64,
    stop_loss: f64,
    stop_limit: Option<f64>,
) -> Result<Exits, ApiError> {
    let bad = |message: &str| ApiError {
        status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        message: message.to_string(),
    };
    for price in [Some(take_profit), Some(stop_loss), stop_limit]
        .into_iter()
        .flatten()
    {
        if !price.is_finite() || price <= 0.0 {
            return Err(bad("bracket prices must be positive"));
        }
    }
    if matches!(req.order_type, OrderType::TrailingStop) {
        return Err(bad("a bracket entry cannot be a trailing stop"));
    }
    let buy = req.side == OrderSide::Buy;
    let (low, high) = if buy {
        (stop_loss, take_profit)
    } else {
        (take_profit, stop_loss)
    };
    if low >= high {
        return Err(bad(if buy {
            "stop_loss must be below take_profit for a buy"
        } else {
            "take_profit must be below stop_loss for a sell"
        }));
    }
    if let Some(entry) = req.limit_price {
        if entry <= low || entry >= high {
            return Err(bad(
                "the entry price must be between take_profit and stop_loss",
            ));
        }
    }
    // The stop-limit's limit sits on the far side of the trigger, so the leg can fill.
    if let Some(limit) = stop_limit {
        let wrong = if buy {
            limit > stop_loss
        } else {
            limit < stop_loss
        };
        if wrong {
            return Err(bad("stop_limit must not be better than stop_loss"));
        }
    }
    Ok(Exits {
        take_profit,
        stop_loss,
        stop_limit,
    })
}

/// Stores the two held exit legs of a bracket in the entry's transaction.
/// `stop_placement` is where the venue holds the stop-loss. Returns the new events to publish after the commit.
/// `native`: the venue holds the legs. They are stored `submitted`, to be sent with the entry as a group.
/// A native leg gets the arrival price now. The OMS legs get it when they are released.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_exits(
    tx: &mut sqlx::PgConnection,
    auth: &AuthContext,
    entry: &OrderAggregateState,
    connection: &str,
    origin: &Origin,
    exits: &Exits,
    stop_placement: Placement,
    native: bool,
    arrival: Option<(f64, chrono::DateTime<chrono::Utc>)>,
) -> Result<Vec<(Uuid, Vec<NewOrderEvent>, AppendResult)>, ApiError> {
    if stop_placement == Placement::Refused {
        return Err(ApiError {
            status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            message: "the venue does not hold stop orders".into(),
        });
    }
    let entry_id = Uuid::parse_str(&entry.order_id).map_err(|e| internal("bad order id", e))?;
    let side = if entry.side == OrderSide::Buy {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    };
    let legs = [
        ("tp", OrderType::Limit, Some(exits.take_profit), None),
        (
            "sl",
            exits.stop_type(),
            exits.stop_limit,
            Some(exits.stop_loss),
        ),
    ];
    let mut published = Vec::new();
    for (tag, order_type, limit_price, stop_price) in legs {
        let leg_id = Uuid::new_v4();
        let cmd = SubmitOrder {
            order_id: leg_id.to_string(),
            client_order_id: format!("{}-{tag}", entry.client_order_id),
            portfolio_id: entry.portfolio_id.clone(),
            account_id: entry.account_id.clone(),
            instrument_id: entry.instrument_id.clone(),
            side,
            order_type,
            time_in_force: TimeInForce::Gtc,
            limit_price,
            stop_price,
            trail_amount: None,
            trail_percent: None,
            quantity: entry.original_qty,
            parent_order_id: Some(entry.order_id.clone()),
            spread_price: false,
            reduce_only: false,
            post_only: false,
        };
        let (submitted, mut events) = submitted_order(auth, cmd)?;
        let state = if native {
            submitted
        } else {
            // The OMS holds the leg from the start.
            let mut aggregate = OrderAggregate::from_state(submitted);
            let metadata = EventMetadata {
                event_id: Uuid::new_v4().to_string(),
                timestamp: chrono::Utc::now(),
                actor: crate::handlers::actor_for(auth),
                occurred_at: None,
            };
            let armed = aggregate
                .decide(
                    OrderCommand::ArmOrder(ArmOrder {
                        order_id: leg_id.to_string(),
                    }),
                    metadata,
                )
                .map_err(map_rejection_to_api_error)?;
            for e in &armed {
                aggregate
                    .apply(e)
                    .map_err(|e| internal("failed to apply domain event", e))?;
            }
            events.extend(
                armed
                    .iter()
                    .map(domain_event_to_new_event)
                    .collect::<Result<Vec<_>, _>>()?,
            );
            aggregate
                .state
                .ok_or_else(|| internal("missing state after arm", "no state"))?
        };
        let link = Link {
            parent: Some(entry_id),
            contingency: Some(BRACKET),
            release_on_fill: true,
            native,
            algo: false,
        };
        insert_order_state(
            tx,
            leg_id,
            &state,
            auth.principal_id,
            connection,
            origin,
            &None,
            link,
        )
        .await?;
        if native {
            crate::tca::arrival::stamp(tx, leg_id, arrival).await.map_err(|e| internal("failed to store the arrival price", e))?;
        }
        let appended = OrderEventStore::append_on(tx, leg_id, 0, &events)
            .await
            .map_err(|e| internal("failed to append order event", e))?;
        published.push((leg_id, events, appended));
    }
    Ok(published)
}

/// Places the orders of a bracket or an OCO pair. Returns the entry, or the first order of the pair.
pub(crate) async fn submit_contingent(
    state: &AppState,
    auth: &AuthContext,
    req: SubmitOrderRequest,
    contingency: crate::handlers::ContingencyRequest,
    origin: Origin,
) -> Result<Uuid, ApiError> {
    use crate::handlers::ContingencyRequest;
    use axum::http::StatusCode;
    let bad = |message: &str| ApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: message.to_string(),
    };
    match contingency {
        ContingencyRequest::Bracket {
            take_profit,
            stop_loss,
            stop_limit,
        } => {
            let exits = bracket_exits(&req, take_profit, stop_loss, stop_limit)?;
            let link = Link {
                native: true,
                ..Link::default()
            };
            crate::order_entry::submit_linked(state, auth, req, origin, link, Some(exits)).await
        }
        ContingencyRequest::Oco { other } => {
            let other = *other;
            if other.contingency.is_some() {
                return Err(bad(
                    "the second order of an OCO pair cannot carry a contingency",
                ));
            }
            if other.portfolio_id != req.portfolio_id {
                return Err(bad(
                    "both orders of an OCO pair must be in the same portfolio",
                ));
            }
            let pool = state.pool();
            let first = crate::handlers::resolve_instrument_ref(pool, &req).await?;
            let second = crate::handlers::resolve_instrument_ref(pool, &other).await?;
            if first != second {
                return Err(bad(
                    "both orders of an OCO pair must trade the same instrument",
                ));
            }
            let second = Uuid::parse_str(&other.order_id).map_err(|_| bad("order_id must be a UUID"))?;
            // A venue that holds the pair gets both orders in one call, once the second is stored.
            let native = oco_pair_fits(&req, &other);
            let anchor = crate::order_entry::submit_linked(
                state,
                auth,
                req,
                origin.clone(),
                Link {
                    contingency: Some(OCO),
                    native,
                    ..Default::default()
                },
                None,
            )
            .await?;
            let held: bool = sqlx::query_scalar("SELECT native_group FROM order_state WHERE order_id = $1")
                .bind(anchor)
                .fetch_one(pool)
                .await
                .map_err(|e| internal("failed to load the first order of the pair", e))?;
            let link = Link {
                parent: Some(anchor),
                contingency: Some(OCO),
                release_on_fill: false,
                native: held,
                algo: false,
            };
            let stored = crate::order_entry::submit_linked(state, auth, other, origin, link, None).await;
            match stored {
                // The group is sent now. If the venue refuses it, every order is rejected there.
                Ok(_) if held => send_pair(state, auth, anchor, second).await.map(|_| anchor),
                Ok(_) => Ok(anchor),
                Err(e) => {
                    // A pair with one leg is not what was asked for.
                    let _ = crate::order_entry::cancel_checked(
                        state,
                        auth,
                        anchor,
                        Some("the second order of the pair was refused".into()),
                    )
                    .await;
                    Err(e)
                }
            }
        }
    }
}

/// A pair that a venue can hold as one OCO: one limit and one stop or stop-limit, the same side and size.
fn oco_pair_fits(a: &SubmitOrderRequest, b: &SubmitOrderRequest) -> bool {
    use OrderType::{Limit, Stop, StopLimit};
    let one_of_each = matches!(
        (a.order_type, b.order_type),
        (Limit, Stop | StopLimit) | (Stop | StopLimit, Limit)
    );
    one_of_each && a.side == b.side && a.quantity == b.quantity
}

/// The first order of a pair was held for a native send. Sends the pair as one if the second is held too
/// and both are on one account. Else each held order goes out alone, as a pair the OMS links.
async fn send_pair(
    state: &AppState,
    auth: &AuthContext,
    anchor: Uuid,
    second: Uuid,
) -> Result<(), ApiError> {
    let rows: Vec<(Uuid, bool, String, Uuid)> = sqlx::query_as(
        "SELECT order_id, native_group, broker_connection_code, account_id FROM order_state \
         WHERE order_id = ANY($1) ORDER BY array_position($1, order_id)",
    )
    .bind([anchor, second])
    .fetch_all(state.pool())
    .await
    .map_err(|e| internal("failed to load the pair", e))?;
    let both_held = rows.iter().all(|r| r.1);
    if both_held && rows[0].2 == rows[1].2 && rows[0].3 == rows[1].3 {
        return send_native(state, auth, &[anchor, second]).await;
    }
    for (id, held, ..) in rows {
        if held {
            send_alone(state, auth, id).await?;
        }
    }
    Ok(())
}

/// What a stored order needs to go to its venue.
struct Stored {
    req: gateway::adapter::BrokerOrderRequest,
    broker_code: String,
    environment: String,
}

async fn stored_request(pool: &sqlx::PgPool, order_id: Uuid) -> Result<Stored, ApiError> {
    let row = sqlx::query(
        "SELECT o.side, o.order_type, o.time_in_force, o.limit_price::float8 AS limit_price, \
                o.stop_price::float8 AS stop_price, o.original_qty::float8 AS qty, a.external_account_ref, \
                c.broker_code, c.environment, bi.broker_symbol, bi.native_id \
         FROM order_state o \
         JOIN account a ON a.id = o.account_id \
         JOIN broker_connection c ON c.code = o.broker_connection_code \
         JOIN broker_instrument bi ON bi.instrument_id = o.instrument_id::bigint AND bi.broker_code = c.broker_code \
         WHERE o.order_id = $1",
    )
    .bind(order_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| internal("failed to load the order", e))?
    .ok_or_else(|| internal("the order has no venue mapping", order_id))?;
    Ok(Stored {
        req: gateway::adapter::BrokerOrderRequest {
            order_id: order_id.to_string(),
            symbol: row.get("broker_symbol"),
            native_id: row.get("native_id"),
            quantity: row.get("qty"),
            side: row.get("side"),
            order_type: row.get("order_type"),
            time_in_force: row.get("time_in_force"),
            limit_price: row.get("limit_price"),
            stop_price: row.get("stop_price"),
            external_account_ref: row.get("external_account_ref"),
            legs: vec![],
            reduce_only: false,
            post_only: false,
        },
        broker_code: row.get("broker_code"),
        environment: row.get("environment"),
    })
}

/// Sends a held member of a native group as a single order, as the OMS-linked path does.
async fn send_alone(state: &AppState, auth: &AuthContext, order_id: Uuid) -> Result<(), ApiError> {
    sqlx::query("UPDATE order_state SET native_group = false WHERE order_id = $1")
        .bind(order_id)
        .execute(state.pool())
        .await
        .map_err(|e| internal("failed to release the order", e))?;
    let s = stored_request(state.pool(), order_id).await?;
    match crate::order_entry::route_stored(state, auth, order_id, &s.broker_code, &s.environment, &s.req, &s.req.symbol).await? {
        crate::order_entry::Routing::Taken(..) => Ok(()),
        crate::order_entry::Routing::Rejected(e) | crate::order_entry::Routing::Unknown(e) => Err(e),
    }
}

/// The exit legs of a native bracket skip the risk gate, so they must be reducing by construction:
/// the opposite side of the entry, the entry's quantity, instrument, account and connection.
/// `Ok(Err(reason))`: they are not.
async fn check_exits(pool: &sqlx::PgPool, ids: &[Uuid]) -> Result<Result<(), String>, ApiError> {
    let rows: Vec<(String, f64, String, Uuid, String)> = sqlx::query_as(
        "SELECT side, original_qty::float8, instrument_id, account_id, broker_connection_code FROM order_state \
         WHERE order_id = ANY($1) ORDER BY array_position($1, order_id)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .map_err(|e| internal("failed to load the bracket", e))?;
    let [entry, exits @ ..] = rows.as_slice() else {
        return Ok(Err("the bracket has no orders".into()));
    };
    let bad = exits.len() != 2
        || exits
            .iter()
            .any(|x| x.0 == entry.0 || x.1 != entry.1 || x.2 != entry.2 || x.3 != entry.3 || x.4 != entry.4);
    Ok(if bad {
        Err("a bracket exit must be the other side of the entry, with its quantity, instrument and account".into())
    } else {
        Ok(())
    })
}

/// A group went to the venue and no clear answer came back. The orders stay `submitted` for recon.
/// The operator is told once per group.
async fn alert_unconfirmed(state: &AppState, ids: &[Uuid], why: &str) {
    let head: Option<(Uuid, String)> = sqlx::query_as("SELECT portfolio_id, instrument_id FROM order_state WHERE order_id = $1")
        .bind(ids[0])
        .fetch_optional(state.pool())
        .await
        .ok()
        .flatten();
    let Some((portfolio_id, instrument_id)) = head else { return };
    let alert = alerts::NewAlert {
        kind: alerts::STOP_NOT_SENT,
        portfolio_id,
        instrument_id: instrument_id.parse().ok(),
        dedupe_key: format!("group_not_confirmed:{}", ids[0]),
        payload: serde_json::json!({ "order_ids": ids, "reason": format!("group not confirmed by the venue: {why}") }),
    };
    if let Err(e) = alerts::raise(state.pool(), alert).await {
        tracing::error!(order_id = %ids[0], error = %e, "cannot raise the group alert");
    }
}

/// Sends stored orders to their venue as one group: a bracket (entry, take-profit, stop-loss) or an OCO pair.
/// The venue takes all of it or none. On a refusal every order is rejected. On an answer that
/// does not settle it, the orders stay `submitted` for recon. On success each order is routed
/// under its own venue id, and a fill on it books to its row.
pub(crate) async fn send_native(
    state: &AppState,
    auth: &AuthContext,
    ids: &[Uuid],
) -> Result<(), ApiError> {
    use crate::order_entry::{book_reject, route_failure, RouteFailure};
    if ids.len() == 3 {
        if let Err(why) = check_exits(state.pool(), ids).await? {
            for id in ids {
                book_reject(state, *id, why.clone()).await;
            }
            return Err(ApiError { status: axum::http::StatusCode::UNPROCESSABLE_ENTITY, message: why });
        }
    }
    let mut stored = Vec::with_capacity(ids.len());
    for id in ids {
        stored.push(stored_request(state.pool(), *id).await?);
    }
    let kind = if ids.len() == 3 { gateway::runtime::Contingency::Bracket } else { gateway::runtime::Contingency::Oco };
    let (broker_code, environment) = (stored[0].broker_code.clone(), stored[0].environment.clone());
    let reject_all = |why: String| async move {
        for id in ids {
            book_reject(state, *id, why.clone()).await;
        }
    };
    let Some(adapter) = state.registry().get(&broker_code, &environment) else {
        let why = format!("no adapter configured for {broker_code}/{environment}");
        reject_all(why.clone()).await;
        return Err(ApiError { status: axum::http::StatusCode::SERVICE_UNAVAILABLE, message: why });
    };
    let group = gateway::adapter::BrokerGroup { kind, orders: stored.into_iter().map(|s| s.req).collect() };
    let answers = match adapter.submit_group(&group).await {
        Ok(answers) if answers.len() == ids.len() => answers,
        Ok(_) => {
            alert_unconfirmed(state, ids, "the venue answered with the wrong number of orders").await;
            return Err(ApiError {
                status: axum::http::StatusCode::BAD_GATEWAY,
                message: format!("{broker_code} answered the group with the wrong number of orders"),
            });
        }
        Err(err) => {
            return Err(match route_failure(&err) {
                RouteFailure::Rejected(why) => {
                    reject_all(why.clone()).await;
                    ApiError { status: axum::http::StatusCode::BAD_GATEWAY, message: format!("broker rejected the group: {why}") }
                }
                RouteFailure::Unknown => {
                    alert_unconfirmed(state, ids, &err.to_string()).await;
                    ApiError {
                        status: axum::http::StatusCode::BAD_GATEWAY,
                        message: format!("failed to send the group to {broker_code}: {err}"),
                    }
                }
            })
        }
    };
    let actor = crate::handlers::actor_for(auth);
    for (id, answer) in ids.iter().zip(answers) {
        crate::order_entry::persist_routed(state.pool(), state.event_bus(), *id, &broker_code, &answer.external_order_id, &actor).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::orders::commands::ExecutionReport;
    use crate::execution::process_execution_report;
    use crate::order_entry::tests::synthetic_world;
    use crate::order_entry::{cancel_checked, submit};
    use gateway::adapter::{BrokerAdapter, BrokerError, BrokerOrderRequest, BrokerOrderResponse};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;

    #[test]
    fn contingency_sweep_pass_maps_to_idle_done() {
        assert_eq!(pass_of((0, 0)), Pass::Idle);
        assert_eq!(
            pass_of((1, 2)),
            Pass::Done("1 cancel started, 2 sent".into())
        );
    }

    /// A venue that gives each order its own id and counts sends and cancels.
    #[derive(Default)]
    struct Venue {
        sent: AtomicUsize,
        canceled: AtomicUsize,
        /// Groups sent natively, and whether the venue refuses them.
        groups: AtomicUsize,
        refuse_groups: std::sync::atomic::AtomicBool,
        /// The group call fails with no clear answer, or answers with too few orders.
        lose_groups: std::sync::atomic::AtomicBool,
        short_groups: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl BrokerAdapter for Venue {
        async fn submit_order(
            &self,
            _: &BrokerOrderRequest,
        ) -> Result<BrokerOrderResponse, BrokerError> {
            let n = self.sent.fetch_add(1, SeqCst);
            Ok(BrokerOrderResponse {
                external_order_id: format!("v-{n}"),
            })
        }
        async fn submit_group(
            &self,
            group: &gateway::adapter::BrokerGroup,
        ) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
            self.groups.fetch_add(1, SeqCst);
            if self.refuse_groups.load(SeqCst) {
                return Err(BrokerError::BrokerRejected("group refused".into()));
            }
            if self.lose_groups.load(SeqCst) {
                return Err(BrokerError::Network("timed out".into()));
            }
            let short = usize::from(self.short_groups.load(SeqCst));
            Ok(group
                .orders
                .iter()
                .skip(short)
                .map(|_| BrokerOrderResponse {
                    external_order_id: format!("g-{}", Uuid::new_v4()),
                })
                .collect())
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), BrokerError> {
            self.canceled.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    struct World {
        state: AppState,
        me: AuthContext,
        pf: Uuid,
        inst: i64,
        venue: Arc<Venue>,
    }

    async fn world(suffix: &str) -> World {
        let (state, me, pf, inst, _) = synthetic_world(suffix).await;
        let venue = Arc::new(Venue::default());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", venue.clone());
        state.swap_registry(registry);
        World {
            state,
            me,
            pf,
            inst,
            venue,
        }
    }

    /// A world on another venue, with a running order engine (a reject is booked by it).
    async fn world_on(broker: &str, suffix: &str) -> World {
        use crate::order_entry::tests::{g_connection, g_defaults, g_instrument, g_list, g_trader, grant_venues};
        let pool = crate::authz_schema_tests::migrated_db().await;
        let (engine, engine_rx) = gateway::contract::EngineHandle::new();
        tokio::spawn(crate::order_engine::run(engine_rx, pool.clone(), crate::event_bus::EventBus::new()));
        let state = crate::strategies::test_support::state_with_engine(pool.clone(), engine);
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, suffix).await;
        let conn = g_connection(&pool, broker).await;
        g_list(&pool, inst, broker).await;
        grant_venues(&pool, pf, &[&conn]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders]).await;
        let venue = Arc::new(Venue::default());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register(broker, "PAPER", venue.clone());
        state.swap_registry(registry);
        World { state, me, pf, inst, venue }
    }

    /// A buy stop-limit: triggers at 110, limit 111.
    fn stop_limit(w: &World, extra: serde_json::Value) -> serde_json::Value {
        let mut body = limit(
            w,
            serde_json::json!({ "order_type": "stop_limit", "stop_price": 110.0, "limit_price": 111.0 }),
        );
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    }

    async fn native_flags(w: &World, ids: &[Uuid]) -> Vec<(String, bool, bool, bool)> {
        sqlx::query_as(
            "SELECT status, external_order_id IS NOT NULL, native_group, release_on_fill FROM order_state \
             WHERE order_id = ANY($1) ORDER BY array_position($1, order_id)",
        )
        .bind(ids)
        .fetch_all(w.state.pool())
        .await
        .unwrap()
    }

    async fn settled(w: &World, ids: &[Uuid], want: &str) {
        for _ in 0..100 {
            let all = native_flags(w, ids).await;
            if all.iter().all(|r| r.0 == want) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("not all {want}: {:?}", native_flags(w, ids).await);
    }

    /// A buy limit order at 100. `extra` overrides fields.
    fn limit(w: &World, extra: serde_json::Value) -> serde_json::Value {
        let mut body = serde_json::json!({
            "order_id": Uuid::new_v4().to_string(),
            "client_order_id": "c",
            "portfolio_id": w.pf.to_string(),
            "instrument_id": w.inst.to_string(),
            "side": "buy",
            "order_type": "limit",
            "time_in_force": "gtc",
            "limit_price": 100.0,
            "quantity": 1.0,
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    }

    /// A sell stop at 90: held by the OMS on this venue.
    fn stop(w: &World, extra: serde_json::Value) -> serde_json::Value {
        let mut body = limit(
            w,
            serde_json::json!({ "side": "sell", "order_type": "stop", "limit_price": null, "stop_price": 90.0 }),
        );
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    }

    async fn place(w: &World, body: serde_json::Value) -> Uuid {
        let req: SubmitOrderRequest = serde_json::from_value(body).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap()
    }

    /// An OCO pair: the anchor and the other order. Returns (anchor, second).
    async fn pair(w: &World, first: serde_json::Value, second: serde_json::Value) -> (Uuid, Uuid) {
        let mut first = first;
        first["contingency"] = serde_json::json!({ "kind": "oco", "other": second });
        let id = place(w, first).await;
        let other: Uuid =
            sqlx::query_scalar("SELECT order_id FROM order_state WHERE parent_order_id = $1")
                .bind(id)
                .fetch_one(w.state.pool())
                .await
                .unwrap();
        (id, other)
    }

    async fn bracket(w: &World, entry: serde_json::Value) -> (Uuid, Uuid, Uuid) {
        let mut entry = entry;
        entry["contingency"] =
            serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let id = place(w, entry).await;
        let legs: Vec<Uuid> = sqlx::query_scalar("SELECT order_id FROM order_state WHERE parent_order_id = $1 ORDER BY client_order_id DESC")
            .bind(id)
            .fetch_all(w.state.pool())
            .await
            .unwrap();
        (id, legs[0], legs[1])
    }

    async fn status(w: &World, id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap()
    }

    async fn qty(w: &World, id: Uuid) -> f64 {
        sqlx::query_scalar("SELECT original_qty::float8 FROM order_state WHERE order_id = $1")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap()
    }

    async fn fill(w: &World, id: Uuid, quantity: f64) {
        let report = ExecutionReport::Fill {
            execution_id: Uuid::new_v4().to_string(),
            fill_qty: quantity,
            fill_price: 100.0,
            venue: "TEST".into(),
        };
        process_execution_report(
            w.state.pool(),
            id,
            report,
            "test",
            Some(w.state.event_bus()),
        )
        .await
        .unwrap();
    }

    async fn venue_closes(w: &World, id: Uuid) {
        let report = ExecutionReport::Canceled {
            reason: None,
            venue: None,
        };
        process_execution_report(
            w.state.pool(),
            id,
            report,
            "test",
            Some(w.state.event_bus()),
        )
        .await
        .unwrap();
    }

    /// Runs the work a booking left, as the supervisor does.
    async fn run_work(w: &World, rx: &mut tokio::sync::broadcast::Receiver<Work>) {
        while let Ok(work) = rx.try_recv() {
            after_commit(&w.state, work.cancels, work.released).await;
        }
    }

    fn submits(w: &World) -> usize {
        w.venue.sent.load(SeqCst)
    }

    fn cancels(w: &World) -> usize {
        w.venue.canceled.load(SeqCst)
    }

    async fn alerts_of(w: &World, kind: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM alert WHERE kind = $1")
            .bind(kind)
            .fetch_one(w.state.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn fill_cancels_armed_sibling_in_the_fill_tx() {
        let w = world("CT1").await;
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            stop(&w, serde_json::json!({})),
        )
        .await;
        assert_eq!(status(&w, second).await, "armed");
        fill(&w, anchor, 1.0).await;
        assert_eq!(
            (
                status(&w, anchor).await.as_str(),
                status(&w, second).await.as_str()
            ),
            ("filled", "canceled")
        );
        // Both changes sit in the same booking: the sibling's cancel event is stamped with the OMS, not a venue.
        let reason: Option<String> = sqlx::query_scalar("SELECT payload_json->'payload'->>'reason' FROM order_event WHERE order_id = $1 AND event_type = 'order_canceled'")
            .bind(second)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!(reason.as_deref(), Some("sibling filled"));
        // The held stop never went to the venue.
        assert_eq!((submits(&w), cancels(&w)), (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_rolled_back_fill_leaves_the_sibling_armed() {
        let w = world("CT2").await;
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            stop(&w, serde_json::json!({})),
        )
        .await;
        let mut tx = w.state.pool().begin().await.unwrap();
        let state = crate::execution::load_state(&mut tx, anchor)
            .await
            .unwrap()
            .unwrap();
        let mut out = Followup::default();
        cancel_siblings_in(&mut tx, &state, &mut out).await.unwrap();
        let inside: String =
            sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1")
                .bind(second)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(inside, "canceled");
        // The fill fails after the sibling cancel: the transaction rolls back.
        tx.rollback().await.unwrap();
        assert_eq!(status(&w, second).await, "armed");
        let events: i64 =
            sqlx::query_scalar("SELECT count(*) FROM order_event WHERE order_id = $1")
                .bind(second)
                .fetch_one(w.state.pool())
                .await
                .unwrap();
        assert_eq!(events, 2);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn fill_marks_routed_sibling_for_venue_cancel() {
        let w = world("CT3").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            limit(&w, serde_json::json!({ "limit_price": 99.0 })),
        )
        .await;
        assert_eq!(submits(&w), 2);
        fill(&w, anchor, 1.0).await;
        // The routed sibling is still open: the venue closes it.
        assert_eq!(status(&w, second).await, "routed");
        let work = rx.try_recv().unwrap();
        assert_eq!(work.cancels.len(), 1);
        assert_eq!(
            (work.cancels[0].order_id, work.cancels[0].needs_venue_cancel),
            (second, true)
        );
        after_commit(&w.state, work.cancels, work.released).await;
        assert_eq!(cancels(&w), 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn second_fill_after_sibling_cancel_is_booked_and_alerted() {
        let w = world("CT4").await;
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            limit(
                &w,
                serde_json::json!({ "limit_price": 99.0, "quantity": 2.0 }),
            ),
        )
        .await;
        fill(&w, anchor, 1.0).await;
        // The venue filled the sibling before it saw the cancel.
        fill(&w, second, 2.0).await;
        assert_eq!(
            (
                status(&w, anchor).await.as_str(),
                status(&w, second).await.as_str()
            ),
            ("filled", "filled")
        );
        let fills: i64 = sqlx::query_scalar("SELECT count(*) FROM order_event WHERE order_id = ANY($1) AND event_type = 'order_filled'")
            .bind([anchor, second])
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!(fills, 2);
        let net: f64 =
            sqlx::query_scalar("SELECT net_qty::float8 FROM position WHERE portfolio_id = $1")
                .bind(w.pf)
                .fetch_one(w.state.pool())
                .await
                .unwrap();
        assert_eq!(net, 3.0);
        assert_eq!(alerts_of(&w, "OCO_DOUBLE_FILL").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn both_routed_legs_filling_at_once_book_once_each() {
        let w = world("CT5").await;
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            limit(&w, serde_json::json!({ "limit_price": 99.0 })),
        )
        .await;
        tokio::join!(fill(&w, anchor, 1.0), fill(&w, second, 1.0));
        let fills: i64 = sqlx::query_scalar("SELECT count(*) FROM order_event WHERE order_id = ANY($1) AND event_type = 'order_filled'")
            .bind([anchor, second])
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!(fills, 2);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_fill_racing_a_stop_trigger_sends_or_cancels_the_stop_never_both() {
        for round in 0..5 {
            let w = world(&format!("CT6{round}")).await;
            let (anchor, second) = pair(
                &w,
                limit(&w, serde_json::json!({})),
                stop(&w, serde_json::json!({})),
            )
            .await;
            let (_, trigger) = tokio::join!(
                fill(&w, anchor, 1.0),
                crate::order_entry::trigger_stop(&w.state, second, 85.0)
            );
            trigger.unwrap();
            let sent_stop = submits(&w) == 2;
            let canceled = status(&w, second).await == "canceled";
            assert!(
                sent_stop != canceled,
                "round {round}: sent {sent_stop}, canceled {canceled}"
            );
            if sent_stop {
                // The stop got out first: the fill asked the venue to cancel it.
                let external: Option<String> = sqlx::query_scalar(
                    "SELECT external_order_id FROM order_state WHERE order_id = $1",
                )
                .bind(second)
                .fetch_one(w.state.pool())
                .await
                .unwrap();
                assert!(external.is_some());
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn bracket_children_are_held_until_the_entry_fills() {
        let w = world("CT7").await;
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({ "quantity": 4.0 }))).await;
        assert_eq!(submits(&w), 1);
        for (leg, order_type) in [(tp, "limit"), (sl, "stop")] {
            let row: (String, String, bool, String, Option<Uuid>) =
                sqlx::query_as("SELECT status, side, release_on_fill, order_type, parent_order_id FROM order_state WHERE order_id = $1")
                    .bind(leg)
                    .fetch_one(w.state.pool())
                    .await
                    .unwrap();
            assert_eq!(
                row,
                (
                    "armed".to_string(),
                    "sell".to_string(),
                    true,
                    order_type.to_string(),
                    Some(entry)
                )
            );
        }
        // A first partial fill releases nothing.
        fill(&w, entry, 1.0).await;
        assert_eq!((status(&w, tp).await.as_str(), submits(&w)), ("armed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn entry_fill_releases_children_sized_to_cum_qty() {
        let w = world("CT8").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({ "quantity": 4.0 }))).await;
        // Partial fill, then the venue closes the entry: the exits take the filled quantity.
        fill(&w, entry, 1.0).await;
        venue_closes(&w, entry).await;
        run_work(&w, &mut rx).await;
        assert_eq!((qty(&w, tp).await, qty(&w, sl).await), (1.0, 1.0));
        // The limit goes to the venue. The stop is held by the OMS and the watcher takes it.
        assert_eq!((status(&w, tp).await.as_str(), submits(&w)), ("routed", 2));
        let held: (String, bool, bool) = sqlx::query_as(
            "SELECT status, synthetic, release_on_fill FROM order_state WHERE order_id = $1",
        )
        .bind(sl)
        .fetch_one(w.state.pool())
        .await
        .unwrap();
        assert_eq!(held, ("armed".to_string(), true, false));
        // A full fill does the same.
        let (entry, tp, _) = bracket(&w, limit(&w, serde_json::json!({ "quantity": 2.0 }))).await;
        fill(&w, entry, 2.0).await;
        run_work(&w, &mut rx).await;
        assert_eq!(
            (qty(&w, tp).await, status(&w, tp).await.as_str().to_string()),
            (2.0, "routed".to_string())
        );
    }

    async fn arrival_of(w: &World, id: Uuid) -> Option<f64> {
        sqlx::query_scalar("SELECT arrival_px::float8 FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_released_exit_leg_gets_the_arrival_price_at_release() {
        let w = world("CT30").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({ "quantity": 2.0 }))).await;
        // waiting legs are not measured
        assert_eq!((arrival_of(&w, tp).await, arrival_of(&w, sl).await), (None, None));
        w.state.marks().set_at(w.inst, 119.0, 121.0, chrono::Utc::now());
        fill(&w, entry, 2.0).await;
        run_work(&w, &mut rx).await;
        // the limit leg goes to the venue now. The synthetic stop waits for its trigger.
        assert_eq!((status(&w, tp).await.as_str(), arrival_of(&w, tp).await), ("routed", Some(120.0)));
        assert_eq!(arrival_of(&w, sl).await, None);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn native_exit_legs_get_the_arrival_price_with_the_entry() {
        let w = world_on("ALPACA", "NA30").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, chrono::Utc::now());
        let mut entry = limit(&w, serde_json::json!({}));
        entry["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let id = place(&w, entry).await;
        let legs: Vec<Uuid> = sqlx::query_scalar("SELECT order_id FROM order_state WHERE parent_order_id = $1").bind(id).fetch_all(w.state.pool()).await.unwrap();
        assert_eq!(arrival_of(&w, id).await, Some(100.0));
        for leg in legs {
            assert_eq!(arrival_of(&w, leg).await, Some(100.0));
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_bracket_cannot_wait_for_approval_so_no_held_entry_has_exit_legs() {
        let w = world_on("ALPACA", "NA31").await;
        crate::order_entry::tests::set_threshold(w.state.pool(), w.pf, 50.0).await;
        let mut entry = limit(&w, serde_json::json!({}));
        entry["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let req: SubmitOrderRequest = serde_json::from_value(entry).unwrap();
        let err = submit(&w.state, &w.me, req, Origin::Api).await.unwrap_err();
        assert!(err.message.contains("grouped orders cannot wait for approval"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_released_exit_is_checked_by_risk_again() {
        let w = world("CT17").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (entry, tp, _) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        crate::risk_kill::tighten(&w.state, w.pf, risk::TradingState::Halted, "pm")
            .await
            .unwrap();
        fill(&w, entry, 1.0).await;
        run_work(&w, &mut rx).await;
        // The halted portfolio refuses the exit: it is canceled, not sent, and the operator is told.
        assert_eq!(
            (status(&w, tp).await.as_str(), submits(&w)),
            ("canceled", 1)
        );
        assert_eq!(alerts_of(&w, "STOP_NOT_SENT").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn long_only_does_not_count_the_other_exit_of_a_bracket() {
        let w = world("CT18").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, 'LONG_ONLY', NULL)")
            .bind(w.pf)
            .execute(w.state.pool())
            .await
            .unwrap();
        fill(&w, entry, 1.0).await;
        run_work(&w, &mut rx).await;
        // Both exits are alternatives, so neither is refused.
        assert_eq!((status(&w, tp).await.as_str(), status(&w, sl).await.as_str()), ("routed", "armed"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_bracket_entry_over_the_threshold_is_blocked() {
        let w = world("CT20").await;
        sqlx::query("INSERT INTO portfolio_approval (portfolio_id, threshold_notional) VALUES ($1, 50)")
            .bind(w.pf)
            .execute(w.state.pool())
            .await
            .unwrap();
        let mut body = limit(&w, serde_json::json!({}));
        body["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let req: SubmitOrderRequest = serde_json::from_value(body).unwrap();
        let e = submit(&w.state, &w.me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("compliance_blocked"), "{}", e.message);
        let held: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE status = 'pending_approval'")
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!(held, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_released_exit_reaches_the_compliance_gate() {
        let w = world("CT19").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (entry, tp, _) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        // An unrelated working sell still counts under long only.
        place(&w, limit(&w, serde_json::json!({ "side": "sell", "limit_price": 120.0 }))).await;
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, 'LONG_ONLY', NULL)")
            .bind(w.pf)
            .execute(w.state.pool())
            .await
            .unwrap();
        fill(&w, entry, 1.0).await;
        run_work(&w, &mut rx).await;
        let reason: String = sqlx::query_scalar("SELECT payload_json->'payload'->>'reason' FROM order_event WHERE order_id = $1 AND event_type = 'order_canceled'")
            .bind(tp)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert!(reason.starts_with("compliance:rule:long_only"), "{reason}");
        assert_eq!(status(&w, tp).await, "canceled");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn entry_canceled_flat_cancels_children() {
        let w = world("CT9").await;
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        venue_closes(&w, entry).await;
        assert_eq!(
            (status(&w, tp).await.as_str(), status(&w, sl).await.as_str()),
            ("canceled", "canceled")
        );
        assert_eq!(submits(&w), 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn bracket_cancel_of_the_entry_cancels_children() {
        let w = world("CT10").await;
        // A held entry (a synthetic stop) is canceled by the OMS itself.
        let entry_body = stop(
            &w,
            serde_json::json!({ "side": "buy", "stop_price": 120.0 }),
        );
        let mut entry_body = entry_body;
        entry_body["contingency"] =
            serde_json::json!({ "kind": "bracket", "take_profit": 150.0, "stop_loss": 100.0 });
        let entry = place(&w, entry_body).await;
        cancel_checked(&w.state, &w.me, entry, None).await.unwrap();
        let states: Vec<String> = sqlx::query_scalar(
            "SELECT status FROM order_state WHERE order_id = $1 OR parent_order_id = $1",
        )
        .bind(entry)
        .fetch_all(w.state.pool())
        .await
        .unwrap();
        assert_eq!(states, ["canceled"; 3]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn bracket_exit_fill_cancels_the_other_exit() {
        let w = world("CT11").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        fill(&w, entry, 1.0).await;
        run_work(&w, &mut rx).await;
        fill(&w, tp, 1.0).await;
        assert_eq!(
            (status(&w, tp).await.as_str(), status(&w, sl).await.as_str()),
            ("filled", "canceled")
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_held_exit_can_be_canceled_alone() {
        let w = world("CT12").await;
        let (_, tp, sl) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        cancel_checked(&w.state, &w.me, tp, None).await.unwrap();
        assert_eq!(
            (status(&w, tp).await.as_str(), status(&w, sl).await.as_str()),
            ("canceled", "armed")
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn oco_cancel_of_one_leg_cancels_both() {
        let w = world("CT13").await;
        // Two held stops: each leg is canceled by the OMS.
        let (anchor, second) = pair(
            &w,
            stop(&w, serde_json::json!({ "stop_price": 80.0 })),
            stop(&w, serde_json::json!({})),
        )
        .await;
        cancel_checked(&w.state, &w.me, second, None).await.unwrap();
        assert_eq!(
            (
                status(&w, anchor).await.as_str(),
                status(&w, second).await.as_str()
            ),
            ("canceled", "canceled")
        );
        // Two routed orders: the venue is asked to cancel both.
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            limit(&w, serde_json::json!({ "limit_price": 99.0 })),
        )
        .await;
        let before = cancels(&w);
        cancel_checked(&w.state, &w.me, anchor, None).await.unwrap();
        assert_eq!(cancels(&w) - before, 2);
        let _ = second;
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn roll_leg_still_cannot_be_canceled_alone() {
        let w = world("CT14").await;
        let parent = place(&w, stop(&w, serde_json::json!({}))).await;
        let leg = place(&w, stop(&w, serde_json::json!({}))).await;
        // A roll leg: a parent and no contingency.
        sqlx::query("UPDATE order_state SET parent_order_id = $2 WHERE order_id = $1")
            .bind(leg)
            .bind(parent)
            .execute(w.state.pool())
            .await
            .unwrap();
        let e = cancel_checked(&w.state, &w.me, leg, None)
            .await
            .unwrap_err();
        assert_eq!(e.message, "cancel the roll, not a leg");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_cancels_oco_and_bracket_legs() {
        use crate::risk_kill::{Actor, KillScope};
        let w = world("CT15").await;
        let (a, b) = pair(
            &w,
            stop(&w, serde_json::json!({ "stop_price": 80.0 })),
            stop(&w, serde_json::json!({})),
        )
        .await;
        let (entry, tp, sl) = bracket(
            &w,
            stop(
                &w,
                serde_json::json!({ "side": "buy", "stop_price": 120.0, "limit_price": null }),
            ),
        )
        .await;
        let admin = Actor {
            principal_id: w.me.principal_id,
            is_admin: true,
        };
        crate::risk_kill::kill(&w.state, &admin, KillScope::All, false)
            .await
            .unwrap();
        for id in [a, b, entry, tp, sl] {
            assert_eq!(status(&w, id).await, "canceled", "{id}");
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn held_exit_legs_do_not_count_as_working_exposure() {
        let w = world("CT16").await;
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 1, 100, 0)")
            .bind(w.pf)
            .bind(w.inst.to_string())
            .execute(w.state.pool())
            .await
            .unwrap();
        // The entry adds to the position. Its two held exits sell 1 each.
        bracket(&w, limit(&w, serde_json::json!({}))).await;
        crate::risk_kill::tighten(&w.state, w.pf, risk::TradingState::Reducing, "pm")
            .await
            .unwrap();
        // Selling the whole position reduces it. It is refused when the held exits count: 1 + 1 + 1 > 1.
        let req: SubmitOrderRequest = serde_json::from_value(limit(
            &w,
            serde_json::json!({ "side": "sell", "limit_price": 120.0 }),
        ))
        .unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_lost_sibling_cancel_is_done_by_the_sweep() {
        let w = world("CT18").await;
        let (anchor, second) = pair(
            &w,
            limit(&w, serde_json::json!({})),
            limit(&w, serde_json::json!({ "limit_price": 99.0 })),
        )
        .await;
        // The work item is never run, as after a restart.
        fill(&w, anchor, 1.0).await;
        assert_eq!(cancels(&w), 0);
        assert_eq!(sweep(&w.state).await, (1, 0), "one cancel started");
        assert_eq!(cancels(&w), 1);
        let _ = second;
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_lost_release_is_sent_again_by_the_sweep() {
        let w = world("CT19").await;
        let (entry, tp, _) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        fill(&w, entry, 1.0).await;
        assert_eq!(
            (status(&w, tp).await.as_str(), submits(&w)),
            ("submitted", 1)
        );
        assert_eq!(sweep(&w.state).await, (0, 1), "one send started");
        assert_eq!((status(&w, tp).await.as_str(), submits(&w)), ("routed", 2));
        // A second sweep sends nothing more.
        assert_eq!(sweep(&w.state).await, (0, 0));
        assert_eq!(submits(&w), 2);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_of_a_mixed_pair_asks_the_venue_for_the_routed_leg() {
        let w = world("CT20").await;
        // An armed anchor and a routed partner.
        let (anchor, second) = pair(
            &w,
            stop(&w, serde_json::json!({})),
            limit(
                &w,
                serde_json::json!({ "side": "sell", "limit_price": 120.0 }),
            ),
        )
        .await;
        cancel_checked(&w.state, &w.me, anchor, None).await.unwrap();
        assert_eq!(status(&w, anchor).await, "canceled");
        assert_eq!(cancels(&w), 1);
        // The routed leg stays open until the venue closes it.
        assert_eq!(status(&w, second).await, "routed");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_racing_a_fill_on_the_other_leg_does_not_deadlock() {
        for round in 0..8 {
            let w = world(&format!("CT21{round}")).await;
            let (anchor, second) = pair(
                &w,
                limit(&w, serde_json::json!({})),
                stop(&w, serde_json::json!({})),
            )
            .await;
            let (routed, held) = (anchor, second);
            let (filled, canceled) = tokio::join!(
                fill(&w, routed, 1.0),
                cancel_checked(&w.state, &w.me, held, None)
            );
            let _ = (filled, canceled);
            assert_eq!(status(&w, routed).await, "filled");
            assert_eq!(status(&w, held).await, "canceled");
        }
    }

    #[test]
    fn bracket_prices_are_checked_against_the_entry() {
        let req = |side: &str, limit: Option<f64>| -> SubmitOrderRequest {
            serde_json::from_value(serde_json::json!({
                "order_id": Uuid::new_v4().to_string(), "client_order_id": "c", "portfolio_id": Uuid::new_v4().to_string(),
                "instrument_id": "1", "side": side, "order_type": "limit", "time_in_force": "gtc", "limit_price": limit, "quantity": 1.0,
            }))
            .unwrap()
        };
        assert!(bracket_exits(&req("buy", Some(100.0)), 110.0, 90.0, None).is_ok());
        assert!(bracket_exits(&req("buy", Some(100.0)), 90.0, 110.0, None).is_err());
        assert!(bracket_exits(&req("buy", Some(100.0)), 99.0, 90.0, None).is_err());
        assert!(bracket_exits(&req("sell", Some(100.0)), 90.0, 110.0, None).is_ok());
        assert!(bracket_exits(&req("sell", Some(100.0)), 110.0, 90.0, None).is_err());
        assert!(bracket_exits(&req("buy", None), 110.0, 90.0, Some(91.0)).is_err());
        assert!(bracket_exits(&req("buy", None), 110.0, 90.0, Some(89.0)).is_ok());
        assert!(bracket_exits(&req("buy", None), 110.0, -1.0, None).is_err());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn native_oco_leg_fill_does_not_double_cancel() {
        let w = world_on("BINANCE", "NA1").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let (anchor, second) = pair(&w, limit(&w, serde_json::json!({})), stop_limit(&w, serde_json::json!({}))).await;
        // One group call, no single orders. Both rows are routed and flagged native.
        assert_eq!((w.venue.groups.load(SeqCst), submits(&w)), (1, 0));
        assert_eq!(
            native_flags(&w, &[anchor, second]).await,
            vec![("routed".to_string(), true, true, false); 2]
        );
        fill(&w, anchor, 1.0).await;
        // The venue holds the group: the OMS asks for no cancel and leaves the sibling to the venue.
        run_work(&w, &mut rx).await;
        assert_eq!((cancels(&w), status(&w, second).await.as_str()), (0, "routed"));
        // The venue's own cancel of the sibling applies once.
        venue_closes(&w, second).await;
        let _ = venue_closes_again(&w, second).await;
        assert_eq!(status(&w, second).await, "canceled");
        let closes: i64 = sqlx::query_scalar("SELECT count(*) FROM order_event WHERE order_id = $1 AND event_type = 'order_canceled'")
            .bind(second)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!((closes, cancels(&w)), (1, 0));
    }

    async fn venue_closes_again(w: &World, id: Uuid) -> bool {
        let report = ExecutionReport::Canceled { reason: None, venue: None };
        process_execution_report(w.state.pool(), id, report, "test", Some(w.state.event_bus())).await.is_ok()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn native_oco_books_both_fills_and_alerts() {
        let w = world_on("BINANCE", "NA2").await;
        let (anchor, second) = pair(&w, limit(&w, serde_json::json!({})), stop_limit(&w, serde_json::json!({}))).await;
        fill(&w, anchor, 1.0).await;
        fill(&w, second, 1.0).await;
        assert_eq!((status(&w, anchor).await.as_str(), status(&w, second).await.as_str()), ("filled", "filled"));
        assert_eq!((alerts_of(&w, "OCO_DOUBLE_FILL").await, cancels(&w)), (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn native_bracket_legs_are_routed_rows_and_the_oms_cancels_nothing() {
        let w = world_on("ALPACA", "NA3").await;
        let mut rx = w.state.event_bus().subscribe_contingency();
        let mut entry = limit(&w, serde_json::json!({}));
        entry["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let id = place(&w, entry).await;
        let legs: Vec<Uuid> = sqlx::query_scalar("SELECT order_id FROM order_state WHERE parent_order_id = $1 ORDER BY client_order_id DESC")
            .bind(id)
            .fetch_all(w.state.pool())
            .await
            .unwrap();
        let (tp, sl) = (legs[0], legs[1]);
        assert_eq!((w.venue.groups.load(SeqCst), submits(&w)), (1, 0));
        // Exit legs are routed, not armed. They wait for the entry in the venue.
        assert_eq!(
            native_flags(&w, &[id, tp, sl]).await,
            vec![
                ("routed".to_string(), true, true, false),
                ("routed".to_string(), true, true, true),
                ("routed".to_string(), true, true, true)
            ]
        );
        // The entry fill releases nothing here, and a take-profit fill cancels nothing here.
        fill(&w, id, 1.0).await;
        fill(&w, tp, 1.0).await;
        run_work(&w, &mut rx).await;
        assert_eq!((submits(&w), cancels(&w), status(&w, sl).await.as_str()), (0, 0, "routed"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn native_exit_legs_count_as_exposure_after_the_entry_fills() {
        use crate::risk_engine::{PgRiskDataProvider, RiskDataProvider, RiskScope};
        let w = world_on("ALPACA", "NA6").await;
        let mut entry = limit(&w, serde_json::json!({}));
        entry["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let id = place(&w, entry).await;
        let inst: String = sqlx::query_scalar("SELECT instrument_id FROM order_state WHERE order_id = $1")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        async fn open_and_sells(w: &World, inst: &str) -> (u32, f64) {
            let mut conn = w.state.pool().acquire().await.unwrap();
            let mut data = PgRiskDataProvider::new(&mut conn);
            let open = data.portfolio_exposure(w.pf, inst).await.unwrap().open_orders;
            let scope = RiskScope { portfolio_id: w.pf, instrument_id: inst };
            (open, data.exposure(&scope).await.unwrap().working_sell_qty)
        }
        // Waiting legs have no size yet: only the entry counts.
        assert_eq!(open_and_sells(&w, &inst).await, (1, 0.0));
        fill(&w, id, 1.0).await;
        // The entry filled: both venue-held exits are live exposure.
        assert_eq!(open_and_sells(&w, &inst).await, (2, 2.0));
        let flags: Vec<bool> = sqlx::query_scalar("SELECT release_on_fill FROM order_state WHERE parent_order_id = $1")
            .bind(id)
            .fetch_all(w.state.pool())
            .await
            .unwrap();
        assert_eq!(flags, vec![false, false]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn venue_that_rejects_a_group_rejects_every_leg() {
        let w = world_on("ALPACA", "NA4").await;
        w.venue.refuse_groups.store(true, SeqCst);
        let mut entry = limit(&w, serde_json::json!({}));
        entry["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
        let entry_id = entry["order_id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let req: SubmitOrderRequest = serde_json::from_value(entry).unwrap();
        let e = submit(&w.state, &w.me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, axum::http::StatusCode::BAD_GATEWAY, "{}", e.message);
        let mut ids: Vec<Uuid> = sqlx::query_scalar("SELECT order_id FROM order_state WHERE parent_order_id = $1")
            .bind(entry_id)
            .fetch_all(w.state.pool())
            .await
            .unwrap();
        ids.push(entry_id);
        assert_eq!(ids.len(), 3);
        settled(&w, &ids, "rejected").await;

        // An OCO pair the same way.
        let w = world_on("BINANCE", "NA5").await;
        w.venue.refuse_groups.store(true, SeqCst);
        let mut first = limit(&w, serde_json::json!({}));
        let second = stop_limit(&w, serde_json::json!({}));
        let (a, b) = (first["order_id"].as_str().unwrap().parse::<Uuid>().unwrap(), second["order_id"].as_str().unwrap().parse::<Uuid>().unwrap());
        first["contingency"] = serde_json::json!({ "kind": "oco", "other": second });
        let req: SubmitOrderRequest = serde_json::from_value(first).unwrap();
        assert!(submit(&w.state, &w.me, req, Origin::Api).await.is_err());
        settled(&w, &[a, b], "rejected").await;
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_venue_without_native_oco_falls_back_to_linked() {
        // Bybit holds no groups: two single orders, no group call.
        let w = world_on("BYBIT", "NA6").await;
        let (a, b) = pair(&w, limit(&w, serde_json::json!({})), stop_limit_as_limit(&w)).await;
        assert_eq!((w.venue.groups.load(SeqCst), submits(&w)), (0, 2));
        assert_eq!(native_flags(&w, &[a, b]).await, vec![("routed".to_string(), true, false, false); 2]);

        // Binance holds an OCO but no bracket: the bracket stays linked, its exits held by the OMS.
        let w = world_on("BINANCE", "NA7").await;
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        assert_eq!((w.venue.groups.load(SeqCst), submits(&w)), (0, 1));
        let flags = native_flags(&w, &[entry, tp, sl]).await;
        assert_eq!(flags.iter().map(|f| (f.0.as_str(), f.2)).collect::<Vec<_>>(), vec![("routed", false), ("armed", false), ("armed", false)]);

        // A pair the venue cannot hold (a plain stop is held by the OMS on Binance) is linked too.
        let (a, b) = pair(&w, limit(&w, serde_json::json!({})), stop(&w, serde_json::json!({ "side": "buy", "stop_price": 120.0 }))).await;
        assert_eq!((w.venue.groups.load(SeqCst), status(&w, a).await.as_str(), status(&w, b).await.as_str()), (0, "routed", "armed"));
        assert!(!native_flags(&w, &[a, b]).await.iter().any(|f| f.2));
    }

    fn stop_limit_as_limit(w: &World) -> serde_json::Value {
        limit(w, serde_json::json!({ "limit_price": 99.0 }))
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_of_one_native_leg_asks_the_venue_for_both() {
        let w = world_on("BINANCE", "NA8").await;
        let (anchor, second) = pair(&w, limit(&w, serde_json::json!({})), stop_limit(&w, serde_json::json!({}))).await;
        cancel_checked(&w.state, &w.me, anchor, None).await.unwrap();
        assert_eq!(cancels(&w), 2);
        let _ = second;
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unconfirmed_group_alerts_once_and_leaves_its_rows_submitted() {
        for short in [false, true] {
            let w = world_on("ALPACA", if short { "NA10" } else { "NA9" }).await;
            w.venue.lose_groups.store(!short, SeqCst);
            w.venue.short_groups.store(short, SeqCst);
            let mut entry = limit(&w, serde_json::json!({}));
            entry["contingency"] = serde_json::json!({ "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 });
            let entry_id = entry["order_id"].as_str().unwrap().parse::<Uuid>().unwrap();
            let req: SubmitOrderRequest = serde_json::from_value(entry).unwrap();
            let e = submit(&w.state, &w.me, req, Origin::Api).await.unwrap_err();
            assert_eq!(e.status, axum::http::StatusCode::BAD_GATEWAY, "{}", e.message);
            let mut ids: Vec<Uuid> = sqlx::query_scalar("SELECT order_id FROM order_state WHERE parent_order_id = $1")
                .bind(entry_id)
                .fetch_all(w.state.pool())
                .await
                .unwrap();
            ids.insert(0, entry_id);
            assert!(native_flags(&w, &ids).await.iter().all(|f| f.0 == "submitted" && !f.1));
            assert_eq!(alerts_of(&w, "STOP_NOT_SENT").await, 1);
            // The same group again raises no second alert.
            send_native(&w.state, &w.me, &ids).await.unwrap_err();
            assert_eq!(alerts_of(&w, "STOP_NOT_SENT").await, 1);
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_native_bracket_exit_must_reduce_the_entry() {
        let w = world_on("BINANCE", "NA11").await;
        let (entry, tp, sl) = bracket(&w, limit(&w, serde_json::json!({}))).await;
        for (column, value) in [("side", "'buy'"), ("original_qty", "5"), ("instrument_id", "'0'")] {
            sqlx::query(&format!("UPDATE order_state SET {column} = {value} WHERE order_id = $1"))
                .bind(tp)
                .execute(w.state.pool())
                .await
                .unwrap();
            let e = send_native(&w.state, &w.me, &[entry, tp, sl]).await.unwrap_err();
            assert_eq!(e.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY, "{column}: {}", e.message);
            assert_eq!(w.venue.groups.load(SeqCst), 0);
            // Put the leg back for the next column.
            let (side, q, inst) = ("sell", 1.0, w.inst.to_string());
            sqlx::query("UPDATE order_state SET side = $2, original_qty = $3, instrument_id = $4 WHERE order_id = $1")
                .bind(tp)
                .bind(side)
                .bind(q)
                .bind(inst)
                .execute(w.state.pool())
                .await
                .unwrap();
        }
    }
}
