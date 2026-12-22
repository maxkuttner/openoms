//! Approve, reject and expire the orders that wait for a second person.
//!
//! Only this module moves an order out of `pending_approval`, besides cancel and kill.
//! Every path locks the order row and checks the status under that lock.
//! Lock order: order row, portfolio `FOR SHARE`, advisory lock, `risk_limits` row.

use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use gateway::adapter::BrokerOrderRequest;
use sqlx::Row;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::alerts;
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::domain::orders::aggregate::{EventMetadata, OrderAggregate};
use crate::domain::orders::commands::{ApproveOrder, ArmOrder, OrderCommand, RejectApproval, StartAlgo, SubmitOrder};
use crate::domain::orders::risk::RiskRejection;
use crate::domain::orders::state::{OrderAggregateState, OrderStatus};
use crate::event_bus::publish_appended;
use crate::event_store::{AppendResult, NewOrderEvent, OrderEventStore};
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::handlers::{actor_for, domain_event_to_new_event, internal, map_rejection_to_api_error, ApiError};
use crate::order_entry::{
    account_route, cancel_locally, gate_refusal, placement, risk_gate, send_held, state_from_row, trailing_price, venue_rules, AccountRoute, GateFacts, Origin, Placement, TriggerOutcome,
    COMPLIANCE_BLOCKED, STATE_COLUMNS,
};
use crate::risk_engine::RiskCheckError;

/// The reason an order shows when nobody decided in time.
const TIMEOUT_REASON: &str = "approval timed out";
/// The actor of events that no person caused.
const ACTOR: &str = "approvals";
const TICK: Duration = Duration::from_secs(60);

/// What an approval did.
#[derive(Debug, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum ApprovalOutcome {
    /// The order went to the venue.
    Routed(Uuid),
    /// A synthetic stop: the OMS holds it again, now armed.
    Armed(Uuid),
    /// An algo parent: the OMS holds it and sends its child orders over the window.
    AlgoStarted(Uuid),
    /// The gate refused the order at approval. It is canceled with this reason.
    Blocked { rule_id: String, reason: String },
    /// The order was sent but the venue gave no clear answer. An alert is raised and recon settles it.
    Unsettled(Uuid),
    /// The order is no longer waiting: a cancel, a kill, a decision or the timeout got there first.
    NotPending,
}

/// An order that waits for a decision.
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct PendingOrder {
    pub order_id: Uuid,
    pub portfolio_id: Uuid,
    pub instrument_id: String,
    /// The instrument symbol; the id when the instrument is gone.
    pub instrument_symbol: String,
    pub side: String,
    pub quantity: f64,
    /// Price x quantity x contract size. None for an order with no price.
    pub notional: Option<f64>,
    pub reason: String,
    pub submitted_by: String,
    /// The submitter's principal id.
    pub submitted_by_id: Uuid,
    pub requested_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// What `step` and `cancel_locally` store: the new events and where they went.
type Stored = (Vec<NewOrderEvent>, AppendResult);

/// A pending order under its row lock.
struct Held {
    state: OrderAggregateState,
    submitter: Uuid,
    overdue: bool,
}

fn not_found() -> ApiError {
    ApiError { status: StatusCode::NOT_FOUND, message: "order not found".to_string() }
}

/// The caller must hold `OrdersApprove` on the order's portfolio. A missing order and a missing
/// permission give the same 403, so the answer does not tell whether an order exists.
async fn authorize(pool: &sqlx::PgPool, auth: &AuthContext, order_id: Uuid) -> Result<Uuid, ApiError> {
    let portfolio_id: Option<Uuid> = sqlx::query_scalar("SELECT portfolio_id FROM order_state WHERE order_id = $1")
        .bind(order_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| internal("failed to load the order", e))?;
    let Some(portfolio_id) = portfolio_id else {
        return Err(ApiError { status: StatusCode::FORBIDDEN, message: "not authorized".to_string() });
    };
    authz::require(pool, auth.principal_id, Permission::OrdersApprove, portfolio_id).await?;
    Ok(portfolio_id)
}

/// Lock the order row. None when the order is not `pending_approval` any more.
async fn lock_held(tx: &mut sqlx::PgConnection, order_id: Uuid) -> Result<Option<Held>, ApiError> {
    let row = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS}, principal_id, COALESCE(approval_expires_at <= now(), false) AS overdue \
         FROM order_state WHERE order_id = $1 FOR UPDATE"
    ))
    .bind(order_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| internal("failed to load order state", e))?;
    let Some(row) = row else { return Ok(None) };
    let state = state_from_row(&row)?;
    if state.status != OrderStatus::PendingApproval {
        return Ok(None);
    }
    Ok(Some(Held { state, submitter: row.get("principal_id"), overdue: row.get("overdue") }))
}

/// The submitter never decides on their own order.
fn not_own_order(held: &Held, auth: &AuthContext) -> Result<(), ApiError> {
    if held.submitter == auth.principal_id {
        return Err(ApiError { status: StatusCode::FORBIDDEN, message: "cannot_approve_own_order".to_string() });
    }
    Ok(())
}

/// Run one command on the order. Store the new state and the events.
async fn step(tx: &mut sqlx::PgConnection, state: OrderAggregateState, cmd: OrderCommand, actor: &str) -> Result<(OrderAggregateState, Stored), ApiError> {
    let order_id = Uuid::parse_str(&state.order_id).map_err(|e| internal("bad order id", e))?;
    let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: actor.to_string(), occurred_at: None };
    let events = OrderAggregate::from_state(state.clone()).decide(cmd, metadata).map_err(map_rejection_to_api_error)?;
    let mut applied = OrderAggregate::from_state(state.clone());
    for event in &events {
        applied.apply(event).map_err(|e| internal("failed to apply domain event", e))?;
    }
    let next = applied.state.ok_or_else(|| internal("missing aggregate state", "no state"))?;
    let updated = sqlx::query("UPDATE order_state SET status = $2, armed_at = $3, synthetic = $4, version = $5, updated_at = now() WHERE order_id = $1 AND version = $6")
        .bind(order_id)
        .bind(next.status.as_str())
        .bind(next.armed_at)
        .bind(next.synthetic)
        .bind(next.version)
        .bind(state.version)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal("failed to update order state", e))?;
    if updated.rows_affected() == 0 {
        return Err(ApiError { status: StatusCode::CONFLICT, message: "order state version mismatch".to_string() });
    }
    let new_events = events.iter().map(domain_event_to_new_event).collect::<Result<Vec<_>, _>>()?;
    let appended = OrderEventStore::append_on(tx, order_id, state.version, &new_events)
        .await
        .map_err(|e| internal("failed to append order audit event", e))?;
    Ok((next, (new_events, appended)))
}

/// One risk log row for a decision. `actor` is None when the system decided.
async fn log(tx: &mut sqlx::PgConnection, actor: Option<Uuid>, action: &str, portfolio_id: Uuid, detail: String) -> Result<(), ApiError> {
    sqlx::query("INSERT INTO risk_event (actor_principal_id, action, scope, portfolio_id, detail) VALUES ($1, $2, 'approval', $3, $4)")
        .bind(actor)
        .bind(action)
        .bind(portfolio_id)
        .bind(detail)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal("failed to write the risk event", e))?;
    Ok(())
}

fn publish(state: &AppState, order_id: Uuid, stored: &[Stored]) {
    for (events, appended) in stored {
        publish_appended(state.event_bus(), order_id, events, appended);
    }
}

/// The rule that refused: the compliance rule id, or the risk code.
fn rule_id_of(rejection: &RiskRejection) -> String {
    if rejection.code == COMPLIANCE_BLOCKED {
        let rest = rejection.message.strip_prefix("compliance:").unwrap_or(&rejection.message);
        return rest.split(": ").next().unwrap_or(rest).to_string();
    }
    rejection.code.clone()
}

/// Approve a held order: run the gate again at the live price, as the submitter. So a submitter who
/// is halted now has the order canceled (`principal_halted`). If the gate passes, send the order,
/// or arm it when it is a synthetic stop. If it refuses, cancel the order with the reason.
pub async fn approve(state: &AppState, auth: &AuthContext, order_id: Uuid) -> Result<ApprovalOutcome, ApiError> {
    crate::authz::require_mfa(auth)?;
    let pool = state.pool().clone();
    let portfolio_id = authorize(&pool, auth, order_id).await?;

    // Everything that needs another connection is read before the transaction starts.
    let (account_id, instrument_id): (Uuid, String) = sqlx::query_as("SELECT account_id, instrument_id FROM order_state WHERE order_id = $1")
        .bind(order_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| internal("failed to load order state", e))?
        .ok_or_else(not_found)?;
    let instrument_id: i64 = instrument_id.parse().map_err(|e| internal("bad instrument id", e))?;
    let AccountRoute { broker_code, environment, external_account_ref, .. } = account_route(&pool, account_id).await?;
    let (quote_currency, contract_size, instrument_class, asset_class): (String, f64, String, Option<String>) =
        sqlx::query_as("SELECT currency, contract_size::double precision, instrument_class, asset_class FROM instrument WHERE id = $1")
            .bind(instrument_id)
            .fetch_one(&pool)
            .await
            .map_err(|e| internal("failed to load instrument", e))?;
    let mapping: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT broker_symbol, native_id FROM broker_instrument WHERE instrument_id = $1 AND broker_code = $2 AND is_tradeable = true")
            .bind(instrument_id)
            .bind(&broker_code)
            .fetch_optional(&pool)
            .await
            .map_err(|e| internal("failed to load broker instrument", e))?;

    let mut tx = pool.begin().await.map_err(|e| internal("failed to start transaction", e))?;
    let Some(held) = lock_held(&mut tx, order_id).await? else { return Ok(ApprovalOutcome::NotPending) };
    if held.overdue {
        return Ok(ApprovalOutcome::NotPending);
    }
    not_own_order(&held, auth)?;
    let (submitter, order) = (held.submitter, held.state);
    // An algo parent never goes to a venue: no placement, no mapping, no adapter.
    let algo = crate::algos::store::load(&mut *tx, order_id).await.map_err(|e| internal("failed to load the algo", e))?;
    // The arrival price restarts at approval: no fresh price, no start. The order stays held.
    let live = match &algo {
        Some(_) => Some(
            crate::algos::place::fresh_price(state.marks().get_any(instrument_id), Utc::now())
                .ok_or_else(|| ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: "no fresh price to start the algo: try again when the market is quoted".to_string() })?,
        ),
        None => None,
    };
    // A held stop is not armed yet, so ask the venue manifest, not the row.
    let placed = if algo.is_some() { Placement::Native } else { placement(&broker_code, order.order_type) };
    let synthetic = placed == Placement::Synthetic;
    // No adapter: refuse before anything is stored. The order stays pending.
    if algo.is_none() && !synthetic && mapping.is_some() && state.registry().get(&broker_code, &environment).is_none() {
        return Err(ApiError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: format!("no adapter configured for {broker_code}/{environment}"),
        });
    }

    // The gate, as at placement, at the live price. The order does not count against itself.
    let order_auth = AuthContext::machine(submitter, ACTOR.to_string());
    let refusal: Option<(String, String)> = if placed == Placement::Refused {
        Some(("placement_refused".to_string(), format!("approval refused: {broker_code} cannot hold a {} order", order.order_type.as_str())))
    } else if algo.is_none() && mapping.is_none() && !synthetic {
        Some(("no_mapping".to_string(), format!("approval refused: no tradeable mapping for the instrument on {broker_code}")))
    } else {
        let cmd = SubmitOrder {
            order_id: order.order_id.clone(),
            client_order_id: order.client_order_id.clone(),
            portfolio_id: order.portfolio_id.clone(),
            account_id: order.account_id.clone(),
            instrument_id: order.instrument_id.clone(),
            side: order.side,
            order_type: order.order_type,
            time_in_force: order.time_in_force,
            limit_price: order.limit_price,
            stop_price: order.stop_price,
            trail_amount: order.trail_amount,
            trail_percent: order.trail_percent,
            quantity: order.leaves_qty,
            parent_order_id: None,
            spread_price: false,
            reduce_only: order.reduce_only,
            post_only: order.post_only,
        };
        let rules = venue_rules(&broker_code);
        // The whole size, at the live mid, else the arrival price.
        let price = match &live {
            Some((px, _)) => Ok(Some(*px)),
            None => trailing_price(state.marks(), &cmd, instrument_id, rules.band_exempt),
        };
        let facts = GateFacts {
            quote_currency: &quote_currency,
            rules,
            contract_size,
            strategy_mark: state.marks().get(instrument_id),
            price,
            exclude_order: Some(order_id),
            phase: crate::compliance::Phase::Approval,
            instrument_class: &instrument_class,
            asset_class: asset_class.as_deref().unwrap_or_default(),
            grouped: false,
        };
        match risk_gate(&mut tx, state, &order_auth, portfolio_id, &cmd, &Origin::Api, facts).await {
            Ok(verdict) => {
                // The approval phase never holds.
                debug_assert!(!matches!(verdict, crate::order_entry::Verdict::Hold { .. }));
                None
            }
            Err(RiskCheckError::Rejected(rejection)) => {
                warn!(order_id = %order_id, code = %rejection.code, "approved order refused by the gate");
                Some((rule_id_of(&rejection), gate_refusal("approval refused", &rejection)))
            }
            Err(RiskCheckError::Data(e)) => return Err(internal("failed to evaluate pre-trade risk", e)),
        }
    };

    let actor = actor_for(auth);
    if let Some((rule_id, reason)) = refusal {
        let stored = cancel_locally(&mut tx, order, Some(reason.clone()), &actor).await?;
        let detail = serde_json::json!({ "by": "gate", "order_id": order_id, "rule_id": rule_id, "reason": reason });
        log(&mut tx, Some(auth.principal_id), "approval_reject", portfolio_id, detail.to_string()).await?;
        tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
        publish(state, order_id, &[stored]);
        return Ok(ApprovalOutcome::Blocked { rule_id, reason });
    }

    let approve = ApproveOrder { order_id: order.order_id.clone(), approver: auth.principal_code.clone() };
    let (mut next, first) = step(&mut tx, order, OrderCommand::ApproveOrder(approve), &actor).await?;
    let mut stored = vec![first];
    if synthetic {
        let (armed, second) = step(&mut tx, next, OrderCommand::ArmOrder(ArmOrder { order_id: order_id.to_string() }), &actor).await?;
        next = armed;
        stored.push(second);
    }
    if algo.is_some() {
        let (started, second) = step(&mut tx, next, OrderCommand::StartAlgo(StartAlgo { order_id: order_id.to_string() }), &actor).await?;
        next = started;
        stored.push(second);
        crate::algos::store::start_approved(&mut *tx, order_id, Utc::now(), live.map_or(0.0, |l| l.0), live.map_or_else(Utc::now, |l| l.1)).await.map_err(|e| internal("failed to start the algo", e))?;
    }
    // A plain order starts to work now. An algo parent has its own price. A stale price leaves NULL.
    if algo.is_none() {
        let at = crate::tca::arrival::price_for(state.marks().get_any(instrument_id), Utc::now());
        crate::tca::arrival::restamp(&mut tx, order_id, at).await.map_err(|e| internal("failed to store the arrival price", e))?;
    }
    log(&mut tx, Some(auth.principal_id), "approval_grant", portfolio_id, serde_json::json!({ "by": "human", "order_id": order_id }).to_string()).await?;
    tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
    publish(state, order_id, &stored);
    if algo.is_some() {
        info!(order_id = %order_id, "held algo parent approved and started");
        state.event_bus().algo_poke().poke();
        return Ok(ApprovalOutcome::AlgoStarted(order_id));
    }
    if synthetic {
        info!(order_id = %order_id, "held stop approved and armed");
        return Ok(ApprovalOutcome::Armed(order_id));
    }

    // Send it as a normal submit does. An answer that is not clear raises an alert.
    let (broker_symbol, native_id) = mapping.unwrap_or_default();
    let broker_req = BrokerOrderRequest {
        order_id: order_id.to_string(),
        symbol: broker_symbol.clone(),
        native_id,
        quantity: next.original_qty,
        side: next.side.as_str().to_string(),
        order_type: next.order_type.as_str().to_string(),
        time_in_force: next.time_in_force.as_str().to_string(),
        limit_price: next.limit_price,
        stop_price: next.stop_price,
        external_account_ref,
        legs: vec![],
        reduce_only: next.reduce_only,
        post_only: next.post_only,
    };
    let sent = send_held(state, &order_auth, order_id, portfolio_id, instrument_id, (&broker_code, &environment), &broker_req, &broker_symbol, alerts::ORDER_NOT_SENT).await;
    Ok(match sent {
        TriggerOutcome::Unsettled => ApprovalOutcome::Unsettled(order_id),
        _ => ApprovalOutcome::Routed(order_id),
    })
}

/// Reject a held order. It is canceled with the reason.
pub async fn reject(state: &AppState, auth: &AuthContext, order_id: Uuid, reason: String) -> Result<(), ApiError> {
    crate::authz::require_mfa(auth)?;
    let pool = state.pool().clone();
    let portfolio_id = authorize(&pool, auth, order_id).await?;
    let reason = reason.trim().to_string();
    if reason.is_empty() {
        return Err(ApiError { status: StatusCode::BAD_REQUEST, message: "reason_required".to_string() });
    }

    let mut tx = pool.begin().await.map_err(|e| internal("failed to start transaction", e))?;
    let Some(held) = lock_held(&mut tx, order_id).await? else {
        return Err(ApiError { status: StatusCode::CONFLICT, message: "order is not waiting for approval".to_string() });
    };
    not_own_order(&held, auth)?;
    let actor = actor_for(auth);
    let rejected = RejectApproval { order_id: held.state.order_id.clone(), approver: auth.principal_code.clone(), reason: reason.clone() };
    let (next, first) = step(&mut tx, held.state, OrderCommand::RejectApproval(rejected), &actor).await?;
    let second = cancel_locally(&mut tx, next, Some(reason.clone()), &actor).await?;
    log(&mut tx, Some(auth.principal_id), "approval_reject", portfolio_id, serde_json::json!({ "by": "human", "order_id": order_id, "reason": reason }).to_string()).await?;
    tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
    publish(state, order_id, &[first, second]);
    Ok(())
}

/// Cancel one order whose time is up. False when it is not pending or not overdue (a decision got there first).
async fn expire_one(state: &AppState, order_id: Uuid) -> Result<bool, ApiError> {
    let mut tx = state.pool().begin().await.map_err(|e| internal("failed to start transaction", e))?;
    let Some(held) = lock_held(&mut tx, order_id).await? else { return Ok(false) };
    if !held.overdue {
        return Ok(false);
    }
    let portfolio_id = Uuid::parse_str(&held.state.portfolio_id).map_err(|e| internal("bad portfolio id", e))?;
    let stored = cancel_locally(&mut tx, held.state, Some(TIMEOUT_REASON.to_string()), ACTOR).await?;
    log(&mut tx, None, "approval_expire", portfolio_id, serde_json::json!({ "by": "timeout", "order_id": order_id }).to_string()).await?;
    tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
    publish(state, order_id, &[stored]);
    Ok(true)
}

/// Cancel every held order whose time is up. Safe to run again and again. Returns how many it canceled.
pub async fn expire_due(state: &AppState) -> Result<usize, ApiError> {
    let due: Vec<Uuid> = sqlx::query_scalar("SELECT order_id FROM order_state WHERE status = 'pending_approval' AND approval_expires_at <= now()")
        .fetch_all(state.pool())
        .await
        .map_err(|e| internal("failed to list overdue approvals", e))?;
    let mut expired = 0;
    for order_id in due {
        match expire_one(state, order_id).await {
            Ok(true) => expired += 1,
            Ok(false) => {}
            Err(e) => error!(order_id = %order_id, error = %e.message, "cannot expire a held order"),
        }
    }
    Ok(expired)
}

/// Run the expiry for good. It reads the database each time, so a restart loses nothing.
pub async fn supervise(state: AppState) {
    loop {
        match tokio::spawn(run(state.clone())).await {
            Ok(()) => return,
            Err(e) => {
                error!(error = %e, "approval expiry stopped; restarting in 5 s");
                registry::panicked(JOB.name, &e.to_string());
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "approval_expiry",
    title: "Approval expiry",
    description: "Times out held orders that nobody approved in time.",
    schedule: Schedule::Every(TICK),
};

async fn run(state: AppState) {
    registry::register(&JOB);
    let mut tick = tokio::time::interval(TICK);
    loop {
        tick.tick().await;
        registry::run(JOB.name, || async {
            let result = expire_due(&state).await;
            match &result {
                Ok(0) => {}
                Ok(n) => info!(expired = n, "held orders timed out"),
                Err(e) => error!(error = %e.message, "approval expiry failed"),
            }
            pass_of(result.map_err(|e| e.message))
        })
        .await;
    }
}

fn pass_of(result: Result<usize, String>) -> Pass {
    match result {
        Ok(0) => Pass::Idle,
        Ok(n) => Pass::done(format!("{n} held orders timed out")),
        Err(e) => Pass::failed(e),
    }
}

/// The held orders on the portfolios where the caller may approve.
pub async fn pending(pool: &sqlx::PgPool, auth: &AuthContext) -> Result<Vec<PendingOrder>, ApiError> {
    let portfolios = authz::visible_portfolios(pool, auth.principal_id, Permission::OrdersApprove)
        .await
        .map_err(|e| internal("permission check failed", e))?;
    sqlx::query_as(
        "SELECT o.order_id, o.portfolio_id, o.instrument_id, COALESCE(i.symbol, o.instrument_id) AS instrument_symbol, o.side, o.leaves_qty::float8 AS quantity, \
                (COALESCE(o.limit_price, o.stop_price) * o.leaves_qty * i.contract_size)::float8 AS notional, \
                COALESCE(o.approval_reason, '') AS reason, p.code AS submitted_by, o.principal_id AS submitted_by_id, \
                o.created_at AS requested_at, o.approval_expires_at AS expires_at \
           FROM order_state o \
           JOIN principal p ON p.id = o.principal_id \
           LEFT JOIN instrument i ON i.id = o.instrument_id::bigint \
          WHERE o.status = 'pending_approval' AND o.portfolio_id = ANY($1) \
          ORDER BY o.created_at",
    )
    .bind(portfolios)
    .fetch_all(pool)
    .await
    .map_err(|e| internal("failed to list held orders", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_entry::tests::{
        buy_limit, event_types, restrict, set_threshold, stop_request, synthetic_world,
        CountingVenue,
    };
    use crate::order_entry::{cancel_checked, submit, Origin};
    use axum::http::StatusCode;
    use risk::TradingState;
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::Arc;

    #[test]
    fn approval_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok(0)), Pass::Idle);
        assert_eq!(pass_of(Ok(3)), Pass::Done("3 held orders timed out".into()));
        assert_eq!(pass_of(Err("db down".to_string())), Pass::Failed("db down".into()));
    }

    struct W {
        state: AppState,
        me: AuthContext,
        pf: Uuid,
        inst: i64,
        venue: Arc<CountingVenue>,
        pm: AuthContext,
    }

    /// A human with `access` (view, trade or manage) on the portfolio.
    async fn person(pool: &sqlx::PgPool, pf: Uuid, access: &str) -> AuthContext {
        let (id, code) = crate::handlers::tests::seed_principal(pool, "ap").await;
        sqlx::query("INSERT INTO portfolio_person_access (portfolio_id, principal_id, access) VALUES ($1, $2, $3)")
            .bind(pf).bind(id).bind(access).execute(pool).await.unwrap();
        AuthContext::machine(id, code)
    }

    /// A portfolio with a threshold of 50, a submitter (a trader) and a pm.
    async fn world(suffix: &str) -> W {
        let (state, me, pf, inst, venue) = synthetic_world(suffix).await;
        set_threshold(state.pool(), pf, 50.0).await;
        let pm = person(state.pool(), pf, "manage").await;
        W { state, me, pf, inst, venue, pm }
    }

    /// Submit a buy limit of 1 at 100. It is held.
    async fn hold(w: &W) -> Uuid {
        let req = buy_limit(w.pf, w.inst);
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        id
    }

    async fn status(w: &W, id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn events(w: &W, id: Uuid) -> Vec<String> {
        event_types(w.state.pool(), &id.to_string()).await
    }

    /// Orders the venue got, and cancels it got.
    fn venue_calls(w: &W) -> (usize, usize) {
        let n = w.venue.0.load(SeqCst);
        (n % 100, n / 100)
    }

    async fn cancel_reason(w: &W, id: Uuid) -> Option<String> {
        sqlx::query_scalar(
            "SELECT payload_json->'payload'->>'reason' FROM order_event WHERE order_id = $1 AND event_type = 'order_canceled'",
        )
        .bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn risk_events(w: &W, action: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM risk_event WHERE action = $1 AND portfolio_id = $2")
            .bind(action).bind(w.pf).fetch_one(w.state.pool()).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn submitter_cannot_approve_own_order() {
        let w = world("AA1").await;
        let id = hold(&w).await;
        // The submitter holds the permission, and still may not approve.
        sqlx::query("UPDATE principal_role SET role_code = 'pm' WHERE principal_id = $1").bind(w.me.principal_id).execute(w.state.pool()).await.unwrap();
        let e = approve(&w.state, &w.me, id).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::FORBIDDEN, "cannot_approve_own_order"));
        assert_eq!(status(&w, id).await, "pending_approval");
        assert!(!events(&w, id).await.contains(&"approval_granted".to_string()));
        assert_eq!(venue_calls(&w), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_submitter_cannot_reject_either() {
        let w = world("AA2").await;
        let id = hold(&w).await;
        sqlx::query("UPDATE principal_role SET role_code = 'pm' WHERE principal_id = $1").bind(w.me.principal_id).execute(w.state.pool()).await.unwrap();
        let e = reject(&w.state, &w.me, id, "no".into()).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::FORBIDDEN, "cannot_approve_own_order"));
        assert_eq!(status(&w, id).await, "pending_approval");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approver_needs_permission_on_the_portfolio() {
        let w = world("AA3").await;
        let pool = w.state.pool().clone();
        let other = crate::groups_api::tests::portfolio(&pool).await;
        let trader = person(&pool, w.pf, "trade").await;
        let viewer = person(&pool, w.pf, "view").await;
        let elsewhere = person(&pool, other, "manage").await;
        let (first, second) = (hold(&w).await, hold(&w).await);
        for who in [&trader, &viewer, &elsewhere] {
            let e = approve(&w.state, who, first).await.unwrap_err();
            assert_eq!(e.status, StatusCode::FORBIDDEN);
            let e = reject(&w.state, who, first, "no".into()).await.unwrap_err();
            assert_eq!(e.status, StatusCode::FORBIDDEN);
        }
        assert_eq!(status(&w, first).await, "pending_approval");
        let admin = person(&pool, w.pf, "manage").await;
        sqlx::query("INSERT INTO principal_admin (principal_id, granted_by) VALUES ($1, 'test')").bind(admin.principal_id).execute(&pool).await.unwrap();
        assert_eq!(approve(&w.state, &admin, first).await.unwrap(), ApprovalOutcome::Routed(first));
        // The test venue gives every order the same id, and a venue id belongs to one row.
        sqlx::query("UPDATE order_state SET external_order_id = order_id::text WHERE external_order_id = 'v-1'").execute(&pool).await.unwrap();
        assert_eq!(approve(&w.state, &w.pm, second).await.unwrap(), ApprovalOutcome::Routed(second));
    }

    fn micros(ago: i64) -> chrono::DateTime<Utc> {
        chrono::DateTime::from_timestamp_micros((Utc::now() - chrono::Duration::seconds(ago)).timestamp_micros()).unwrap()
    }

    async fn arrival(w: &W, id: Uuid) -> (Option<f64>, Option<chrono::DateTime<Utc>>) {
        sqlx::query_as("SELECT arrival_px::float8, arrival_at FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approval_stamps_the_arrival_price() {
        let w = world("AA20").await;
        w.state.marks().set_at(w.inst, 89.0, 91.0, micros(1));
        let id = hold(&w).await;
        assert_eq!(arrival(&w, id).await, (None, None));
        let ts = micros(2);
        w.state.marks().set_at(w.inst, 99.0, 101.0, ts);
        approve(&w.state, &w.pm, id).await.unwrap();
        assert_eq!(arrival(&w, id).await, (Some(100.0), Some(ts)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approval_with_a_stale_price_still_approves_and_leaves_null() {
        let w = world("AA21").await;
        let id = hold(&w).await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, micros(300));
        approve(&w.state, &w.pm, id).await.unwrap();
        assert_eq!(arrival(&w, id).await, (None, None));
        assert_ne!(status(&w, id).await, "pending_approval");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_routes_the_order_once() {
        let w = world("AA4").await;
        let id = hold(&w).await;
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::Routed(id));
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::NotPending);
        assert_eq!(venue_calls(&w), (1, 0));
        assert_eq!(status(&w, id).await, "routed");
        let ev = events(&w, id).await;
        assert_eq!(ev, ["order_submitted", "compliance_checked", "approval_requested", "approval_granted", "order_routed"]);
        assert_eq!(risk_events(&w, "approval_grant").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_runs_the_gate_again() {
        let w = world("AA5").await;
        let pool = w.state.pool().clone();
        let (limit, restricted, halted) = (hold(&w).await, hold(&w).await, hold(&w).await);

        // A limit that the order now breaks. With a mark, the working orders have a value.
        w.state.marks().set(w.inst, 99.0, 101.0, None, "TEST", false);
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_gross_exposure) VALUES ($1, 50)").bind(w.pf).execute(&pool).await.unwrap();
        let out = approve(&w.state, &w.pm, limit).await.unwrap();
        assert!(matches!(out, ApprovalOutcome::Blocked { .. }), "{out:?}");
        assert_eq!(status(&w, limit).await, "canceled");
        let why = cancel_reason(&w, limit).await.unwrap();
        assert!(why.contains("exposure"), "{why}");
        sqlx::query("DELETE FROM portfolio_limit WHERE portfolio_id = $1").bind(w.pf).execute(&pool).await.unwrap();

        // A restriction added after the hold.
        restrict(&pool, w.inst).await;
        let ApprovalOutcome::Blocked { rule_id, reason } = approve(&w.state, &w.pm, restricted).await.unwrap() else { panic!("not blocked") };
        assert!(reason.starts_with("compliance:"), "{reason}");
        assert!(reason.contains(&rule_id), "{reason}");
        assert_eq!(status(&w, restricted).await, "canceled");
        assert_eq!(cancel_reason(&w, restricted).await.unwrap(), reason);
        sqlx::query("DELETE FROM restricted_instrument").execute(&pool).await.unwrap();

        // The portfolio is halted.
        crate::risk_kill::tighten(&w.state, w.pf, TradingState::Halted, "pm").await.unwrap();
        let out = approve(&w.state, &w.pm, halted).await.unwrap();
        assert!(matches!(out, ApprovalOutcome::Blocked { .. }), "{out:?}");
        assert_eq!(status(&w, halted).await, "canceled");

        assert_eq!(venue_calls(&w), (0, 0));
        assert_eq!(risk_events(&w, "approval_reject").await, 3);
    }

    /// One winner: the order is canceled and never sent, or it is sent and not canceled here.
    async fn one_winner(w: &W, id: Uuid, before: (usize, usize), approved: bool) {
        let (sent, cancels) = (venue_calls(w).0 - before.0, venue_calls(w).1 - before.1);
        let status = status(w, id).await;
        assert!(sent <= 1, "sent {sent} times");
        assert_eq!(approved, sent == 1, "approved {approved}, sent {sent}");
        if sent == 0 {
            assert_eq!(status, "canceled");
        }
        if status == "canceled" {
            // Sent, then canceled: the venue got the cancel too, as for a plain submit.
            assert!(sent == 0 || cancels == 1, "sent {sent}, venue cancels {cancels}");
        } else {
            let routed = events(w, id).await.iter().filter(|e| *e == "order_routed").count();
            assert_eq!(routed, sent);
        }
        // The test venue gives every order the same id, and a venue id belongs to one row.
        sqlx::query("UPDATE order_state SET external_order_id = order_id::text WHERE external_order_id = 'v-1'").execute(w.state.pool()).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_and_cancel_race_has_one_winner() {
        let w = world("AA6").await;
        for _ in 0..20 {
            let id = hold(&w).await;
            let before = venue_calls(&w);
            let (approved, _) = tokio::join!(approve(&w.state, &w.pm, id), cancel_checked(&w.state, &w.me, id, None));
            one_winner(&w, id, before, approved.unwrap() == ApprovalOutcome::Routed(id)).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_and_reject_race_has_one_winner() {
        let w = world("AA7").await;
        let pm2 = person(w.state.pool(), w.pf, "manage").await;
        for _ in 0..10 {
            let id = hold(&w).await;
            let before = venue_calls(&w);
            let (approved, rejected) = tokio::join!(approve(&w.state, &w.pm, id), reject(&w.state, &pm2, id, "no".into()));
            let approved = approved.unwrap() == ApprovalOutcome::Routed(id);
            assert_ne!(approved, rejected.is_ok());
            one_winner(&w, id, before, approved).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn two_approves_race_has_one_winner() {
        let w = world("AA8").await;
        let pm2 = person(w.state.pool(), w.pf, "manage").await;
        for _ in 0..10 {
            let id = hold(&w).await;
            let before = venue_calls(&w);
            let (a, b) = tokio::join!(approve(&w.state, &w.pm, id), approve(&w.state, &pm2, id));
            let routed = [a.unwrap(), b.unwrap()].iter().filter(|o| **o == ApprovalOutcome::Routed(id)).count();
            assert_eq!(routed, 1);
            one_winner(&w, id, before, true).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_and_expire_race_has_one_winner() {
        let w = world("AA9").await;
        for _ in 0..10 {
            let id = hold(&w).await;
            sqlx::query("UPDATE order_state SET approval_expires_at = now() + interval '20 milliseconds' WHERE order_id = $1")
                .bind(id).execute(w.state.pool()).await.unwrap();
            let before = venue_calls(&w);
            let (approved, expired) = tokio::join!(approve(&w.state, &w.pm, id), async {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                expire_due(&w.state).await
            });
            expired.unwrap();
            // The next tick of the loop takes what is left.
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            expire_due(&w.state).await.unwrap();
            one_winner(&w, id, before, approved.unwrap() == ApprovalOutcome::Routed(id)).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_and_kill_race_has_one_winner() {
        for round in 0..3 {
            let w = world(&format!("AB{round}")).await;
            let id = hold(&w).await;
            let before = venue_calls(&w);
            let admin = crate::risk_kill::Actor { principal_id: w.pm.principal_id, is_admin: true };
            let (approved, killed) = tokio::join!(
                approve(&w.state, &w.pm, id),
                crate::risk_kill::kill(&w.state, &admin, crate::risk_kill::KillScope::All, false)
            );
            killed.unwrap();
            // A kill that comes after the send cancels at the venue.
            one_winner(&w, id, before, approved.map(|o| o == ApprovalOutcome::Routed(id)).unwrap_or(false)).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_placement_the_venue_refuses_is_canceled_not_routed() {
        let w = world("AD1").await;
        let id = hold(&w).await;
        // BYBIT holds no stop-limit, and the OMS does not hold it either.
        sqlx::query("UPDATE order_state SET order_type = 'stop_limit', stop_price = 100 WHERE order_id = $1").bind(id).execute(w.state.pool()).await.unwrap();
        let ApprovalOutcome::Blocked { rule_id, reason } = approve(&w.state, &w.pm, id).await.unwrap() else { panic!("not blocked") };
        assert_eq!(rule_id, "placement_refused");
        assert!(reason.contains("cannot hold a stop_limit order"), "{reason}");
        assert_eq!((status(&w, id).await.as_str(), venue_calls(&w)), ("canceled", (0, 0)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_halted_submitter_has_the_held_order_canceled() {
        let w = world("AD2").await;
        let id = hold(&w).await;
        sqlx::query("INSERT INTO principal_halt (principal_id) VALUES ($1)").bind(w.me.principal_id).execute(w.state.pool()).await.unwrap();
        let ApprovalOutcome::Blocked { rule_id, .. } = approve(&w.state, &w.pm, id).await.unwrap() else { panic!("not blocked") };
        assert_eq!(rule_id, "principal_halted");
        assert_eq!(status(&w, id).await, "canceled");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_gate_refusal_is_marked_in_the_risk_log() {
        let w = world("AD3").await;
        let id = hold(&w).await;
        restrict(w.state.pool(), w.inst).await;
        approve(&w.state, &w.pm, id).await.unwrap();
        let detail: String = sqlx::query_scalar("SELECT detail FROM risk_event WHERE action = 'approval_reject' AND portfolio_id = $1")
            .bind(w.pf).fetch_one(w.state.pool()).await.unwrap();
        let json: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(json["by"], "gate");
        assert!(json["reason"].as_str().unwrap().starts_with("compliance:"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_missing_order_and_a_missing_permission_look_the_same() {
        let w = world("AD4").await;
        let id = hold(&w).await;
        let stranger = person(w.state.pool(), crate::groups_api::tests::portfolio(w.state.pool()).await, "manage").await;
        let a = approve(&w.state, &stranger, id).await.unwrap_err();
        let b = approve(&w.state, &stranger, Uuid::new_v4()).await.unwrap_err();
        assert_eq!((a.status, a.message.clone()), (b.status, b.message.clone()));
        let c = reject(&w.state, &stranger, Uuid::new_v4(), "x".into()).await.unwrap_err();
        assert_eq!((c.status, c.message), (a.status, a.message));
    }

    /// A venue whose answer is lost on the way back.
    struct LostAnswer;

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for LostAnswer {
        async fn submit_order(&self, _: &BrokerOrderRequest) -> Result<gateway::adapter::BrokerOrderResponse, gateway::adapter::BrokerError> {
            Err(gateway::adapter::BrokerError::Network("connection reset".into()))
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), gateway::adapter::BrokerError> {
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unconfirmed_send_is_unsettled_and_raises_one_alert() {
        let w = world("AD6").await;
        let id = hold(&w).await;
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", Arc::new(LostAnswer));
        w.state.swap_registry(registry);
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::Unsettled(id));
        assert_eq!(status(&w, id).await, "submitted");
        let alerts: Vec<(String, String)> = sqlx::query_as("SELECT kind, dedupe_key FROM alert").fetch_all(w.state.pool()).await.unwrap();
        assert_eq!(alerts, [("ORDER_NOT_SENT".to_string(), format!("order_not_sent:{id}"))]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn reject_needs_a_reason() {
        let w = world("AD5").await;
        let id = hold(&w).await;
        for blank in ["", "   "] {
            let e = reject(&w.state, &w.pm, id, blank.into()).await.unwrap_err();
            assert_eq!((e.status, e.message.as_str()), (StatusCode::BAD_REQUEST, "reason_required"));
        }
        assert_eq!(status(&w, id).await, "pending_approval");
        reject(&w.state, &w.pm, id, "  too big ".into()).await.unwrap();
        assert_eq!(cancel_reason(&w, id).await.as_deref(), Some("too big"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approve_after_expiry_is_refused() {
        let w = world("AC1").await;
        let id = hold(&w).await;
        sqlx::query("UPDATE order_state SET approval_expires_at = now() - interval '1 minute' WHERE order_id = $1").bind(id).execute(w.state.pool()).await.unwrap();
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::NotPending);
        assert_eq!(status(&w, id).await, "pending_approval");
        assert_eq!(expire_due(&w.state).await.unwrap(), 1);
        assert_eq!(status(&w, id).await, "canceled");
        assert_eq!(expire_due(&w.state).await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn reject_cancels_with_the_reason() {
        let w = world("AC2").await;
        let id = hold(&w).await;
        reject(&w.state, &w.pm, id, "too big".into()).await.unwrap();
        let ev = events(&w, id).await;
        assert_eq!(ev[ev.len() - 2..], ["approval_rejected", "order_canceled"]);
        assert_eq!(status(&w, id).await, "canceled");
        assert_eq!(cancel_reason(&w, id).await.as_deref(), Some("too big"));
        assert_eq!(venue_calls(&w), (0, 0));
        assert_eq!(risk_events(&w, "approval_reject").await, 1);
        let e = reject(&w.state, &w.pm, id, "again".into()).await.unwrap_err();
        assert_eq!(e.status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn expire_due_cancels_only_overdue_orders() {
        let w = world("AC3").await;
        let (late, fresh) = (hold(&w).await, hold(&w).await);
        sqlx::query("UPDATE order_state SET approval_expires_at = now() - interval '1 second' WHERE order_id = $1").bind(late).execute(w.state.pool()).await.unwrap();
        assert_eq!(expire_due(&w.state).await.unwrap(), 1);
        assert_eq!((status(&w, late).await.as_str(), status(&w, fresh).await.as_str()), ("canceled", "pending_approval"));
        assert_eq!(cancel_reason(&w, late).await.as_deref(), Some("approval timed out"));
        assert_eq!(risk_events(&w, "approval_expire").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_synthetic_stop_is_armed_on_approval() {
        let w = world("AC4").await;
        let req = stop_request(w.pf, w.inst, serde_json::json!({ "limit_price": null }));
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::Armed(id));
        let (status, armed_at): (String, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as("SELECT status, armed_at FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(status, "armed");
        assert!(armed_at.is_some());
        let ev = events(&w, id).await;
        assert_eq!(ev[ev.len() - 2..], ["approval_granted", "stop_armed"]);
        assert_eq!(venue_calls(&w), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pending_lists_only_portfolios_the_caller_may_approve() {
        let w = world("AC5").await;
        let pool = w.state.pool().clone();
        let id = hold(&w).await;
        let other = crate::groups_api::tests::portfolio(&pool).await;
        let elsewhere = person(&pool, other, "manage").await;
        let rows = pending(&pool, &w.pm).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!((row.order_id, row.portfolio_id, row.side.as_str(), row.quantity), (id, w.pf, "buy", 1.0));
        assert_eq!((row.submitted_by.as_str(), row.notional), (w.me.principal_code.as_str(), Some(100.0)));
        assert_eq!(row.submitted_by_id, w.me.principal_id);
        assert!(!row.instrument_symbol.is_empty());
        assert!(row.reason.contains("approval threshold"), "{}", row.reason);
        assert!(row.expires_at.is_some());
        assert!(pending(&pool, &elsewhere).await.unwrap().is_empty());
        assert!(pending(&pool, &w.me).await.unwrap().is_empty());
    }

    /// A twap parent of 10 at the mark of 99 / 101. `extra` overrides any field of the request.
    async fn algo_parent(w: &W, extra: serde_json::Value) -> Uuid {
        w.state.marks().set_at(w.inst, 99.0, 101.0, Utc::now());
        let end = (Utc::now() + chrono::Duration::minutes(60)).to_rfc3339();
        let mut body = serde_json::json!({
            "side": "buy", "order_type": "market", "stop_price": null, "quantity": 10.0,
            "algo": { "kind": "twap", "end_at": end },
        });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let req = stop_request(w.pf, w.inst, body);
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        id
    }

    async fn algo_state(w: &W, id: Uuid) -> (String, chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
        sqlx::query_as("SELECT state, start_at, end_at FROM algo_order WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn held_parent_starts_on_approval() {
        let w = world("AC6").await;
        let id = algo_parent(&w, serde_json::json!({})).await;
        assert_eq!((status(&w, id).await.as_str(), algo_state(&w, id).await.0.as_str()), ("pending_approval", "pending_approval"));
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::AlgoStarted(id));
        assert_eq!((status(&w, id).await.as_str(), algo_state(&w, id).await.0.as_str()), ("armed", "running"));
        let (synthetic, external): (bool, Option<String>) =
            sqlx::query_as("SELECT synthetic, external_order_id FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((synthetic, external), (false, None));
        let ev = events(&w, id).await;
        assert_eq!(ev[ev.len() - 2..], ["approval_granted", "algo_started"]);
        assert_eq!(venue_calls(&w), (0, 0));
        // a second approval finds nothing to approve
        assert_eq!(approve(&w.state, &w.pm, id).await.unwrap(), ApprovalOutcome::NotPending);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approval_moves_a_past_start_to_now_and_keeps_the_window_length() {
        let w = world("AC7").await;
        let (start, end) = (Utc::now() - chrono::Duration::minutes(30), Utc::now() + chrono::Duration::minutes(30));
        let id = algo_parent(&w, serde_json::json!({ "algo": { "kind": "twap", "start_at": start.to_rfc3339(), "end_at": end.to_rfc3339() } })).await;
        let before = Utc::now();
        approve(&w.state, &w.pm, id).await.unwrap();
        let (_, new_start, new_end) = algo_state(&w, id).await;
        assert!(new_start >= before && new_start <= Utc::now(), "{new_start}");
        assert_eq!((new_end - new_start).num_seconds(), (end - start).num_seconds());
        // a start in the future stays
        let later = Utc::now() + chrono::Duration::minutes(10);
        let other = algo_parent(&w, serde_json::json!({ "algo": { "kind": "twap", "start_at": later.to_rfc3339(), "end_at": (later + chrono::Duration::hours(1)).to_rfc3339() } })).await;
        approve(&w.state, &w.pm, other).await.unwrap();
        assert_eq!(algo_state(&w, other).await.1.timestamp(), later.timestamp());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approval_runs_the_gate_again_for_an_algo_parent() {
        let w = world("AC8").await;
        let id = algo_parent(&w, serde_json::json!({})).await;
        sqlx::query("UPDATE portfolio SET trading_state = 'HALTED' WHERE id = $1").bind(w.pf).execute(w.state.pool()).await.unwrap();
        let outcome = approve(&w.state, &w.pm, id).await.unwrap();
        assert!(matches!(outcome, ApprovalOutcome::Blocked { .. }), "{outcome:?}");
        assert_eq!((status(&w, id).await.as_str(), algo_state(&w, id).await.0.as_str()), ("canceled", "canceled"));
        assert_eq!(venue_calls(&w), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn reject_and_timeout_end_a_held_algo() {
        let w = world("AC9").await;
        let rejected = algo_parent(&w, serde_json::json!({})).await;
        reject(&w.state, &w.pm, rejected, "no".into()).await.unwrap();
        assert_eq!((status(&w, rejected).await.as_str(), algo_state(&w, rejected).await.0.as_str()), ("canceled", "canceled"));
        let late = algo_parent(&w, serde_json::json!({})).await;
        sqlx::query("UPDATE order_state SET approval_expires_at = now() - interval '1 minute' WHERE order_id = $1").bind(late).execute(w.state.pool()).await.unwrap();
        assert!(expire_one(&w.state, late).await.unwrap());
        assert_eq!((status(&w, late).await.as_str(), algo_state(&w, late).await.0.as_str()), ("canceled", "canceled"));
    }

    /// The approval timeout cancels `pending_approval` orders only. A running algo parent is `armed`.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_approval_timeout_leaves_a_running_algo_parent_alone() {
        let w = world("AC10").await;
        let id = algo_parent(&w, serde_json::json!({})).await;
        approve(&w.state, &w.pm, id).await.unwrap();
        sqlx::query("UPDATE order_state SET approval_expires_at = now() - interval '1 minute' WHERE order_id = $1").bind(id).execute(w.state.pool()).await.unwrap();
        assert!(!expire_one(&w.state, id).await.unwrap());
        assert_eq!((status(&w, id).await.as_str(), algo_state(&w, id).await.0.as_str()), ("armed", "running"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn approval_resets_the_arrival_price_or_is_refused_without_one() {
        let w = world("AC11").await;
        let id = algo_parent(&w, serde_json::json!({})).await;
        // the market went stale while the order waited
        w.state.marks().set_at(w.inst, 99.0, 101.0, Utc::now() - chrono::Duration::minutes(5));
        let e = approve(&w.state, &w.pm, id).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert_eq!((status(&w, id).await.as_str(), algo_state(&w, id).await.0.as_str()), ("pending_approval", "pending_approval"));
        // a fresh quote: the arrival price is the new mid
        let ts = chrono::DateTime::from_timestamp_micros((Utc::now() - chrono::Duration::seconds(2)).timestamp_micros()).unwrap();
        w.state.marks().set_at(w.inst, 199.0, 201.0, ts);
        approve(&w.state, &w.pm, id).await.unwrap();
        let (px, at): (f64, chrono::DateTime<Utc>) = sqlx::query_as("SELECT arrival_px, arrival_at FROM algo_order WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((px, at), (200.0, ts));
    }
}
