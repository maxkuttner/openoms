//! Child placement: one slice of an algo parent goes out once, as a normal limit order.
//!
//! The claim row `algo_slice (order_id, seq)` and the child order are written in one transaction,
//! under the parent's row lock. The child id is `uuid_v5(parent, seq)`. A second pass finds the claim.
//! A crash before the commit leaves no claim and no child, so the slice is tried again.
//! A crash after the commit but before the venue took the child leaves a stored `submitted` child
//! with no venue id. The claim stops a second child. `resend_unrouted` sends that child again.
//! A crash after the venue took the child but before the routing is stored is the same window as
//! `trigger_stop`: recon adopts the venue order.

use chrono::{DateTime, Utc};
use gateway::adapter::BrokerOrderRequest;
use sqlx::Row;
use uuid::Uuid;

use super::store;
use crate::domain::orders::state::OrderAggregateState;
use crate::alerts;
use crate::app_state::AppState;
use crate::auth::{AuthContext, AuthMethod};
use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::state::{OrderStatus, OrderType, TimeInForce};
use crate::event_bus::publish_appended;
use crate::event_store::OrderEventStore;
use crate::handlers::{internal, ApiError};
use crate::order_entry::{
    cancel_locally, deliver, gate_refusal, gate_trigger, insert_order_state, send_facts, state_from_row, submitted_order, venue_rules, Delivery,
    GateFacts, Link, Origin, SendFacts, STATE_COLUMNS,
};

const ACTOR: &str = "algo";
/// The `contingency` of an algo child.
pub const CONTINGENCY: &str = "algo";
const EPS: f64 = 1e-9;

/// What `place_slice` did.
#[derive(Debug, PartialEq)]
pub enum Sent {
    /// The child is stored and sent (or sent without a clear answer: it stays `submitted`).
    Sent(Uuid),
    /// The gate or the venue refused the child. The reason is on the slice.
    Refused(String),
    /// The slice was claimed before. Nothing changed.
    AlreadySent,
    /// The parent is closed or the algo is not running. Nothing was written.
    ParentGone,
    /// No adapter for the venue. Nothing was written.
    NoAdapter,
    /// No price, or no quantity free now (working children hold the rest). Nothing was written.
    Waits,
    /// What is left of the parent is below one lot. The algo can end. Nothing was written.
    Dust,
}

/// Rounds down to the lot (1e-8 if the instrument has none).
fn floor_to_lot(qty: f64, lot: Option<f64>) -> f64 {
    let lot = lot.filter(|l| *l > 0.0).unwrap_or(1e-8);
    ((qty / lot) + EPS).floor() * lot
}

/// Places slice `seq` of `parent`: `qty` at `price` (the limit price of the child).
pub async fn place_slice(
    state: &AppState,
    parent: Uuid,
    seq: i32,
    due_at: DateTime<Utc>,
    qty: f64,
    price: Option<f64>,
) -> Result<Sent, ApiError> {
    place(state, parent, seq, due_at, qty, price, false, None).await
}

/// Places the last slice of a window. With no `cap` it is a market child (`price` only gates it).
/// With the parent's price `cap` it is a marketable limit child at the cap. The scheduler cancels it at the next pass.
pub async fn place_market(state: &AppState, parent: Uuid, seq: i32, due_at: DateTime<Utc>, qty: f64, price: Option<f64>, cap: Option<f64>) -> Result<Sent, ApiError> {
    place(state, parent, seq, due_at, qty, price, cap.is_none(), cap).await
}

async fn place(
    state: &AppState,
    parent: Uuid,
    seq: i32,
    due_at: DateTime<Utc>,
    qty: f64,
    price: Option<f64>,
    market: bool,
    cap: Option<f64>,
) -> Result<Sent, ApiError> {
    let Some(price) = price else { return Ok(Sent::Waits) };
    let pool = state.pool().clone();
    // Everything that needs another connection is read before the transaction starts.
    let head: Option<(String, String)> = sqlx::query_as("SELECT account_id::text, instrument_id FROM order_state WHERE order_id = $1")
        .bind(parent)
        .fetch_optional(&pool)
        .await
        .map_err(|e| internal("failed to load order state", e))?;
    let Some((account_id, instrument_id)) = head else { return Ok(Sent::ParentGone) };
    let account_id = Uuid::parse_str(&account_id).map_err(|e| internal("bad account id", e))?;
    let instrument_id: i64 = instrument_id.parse().map_err(|e| internal("bad instrument id", e))?;
    let facts = send_facts(&pool, account_id, instrument_id).await?;
    if facts.mapping.is_some() && state.registry().get(&facts.route.broker_code, &facts.route.environment).is_none() {
        return Ok(Sent::NoAdapter);
    }

    let mut tx = pool.begin().await.map_err(|e| internal("failed to start transaction", e))?;
    // The parent row first: fill booking and kill take it first too.
    let row = sqlx::query(&format!("SELECT {STATE_COLUMNS}, principal_id FROM order_state WHERE order_id = $1 FOR UPDATE"))
        .bind(parent)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| internal("failed to load order state", e))?;
    let Some(row) = row else { return Ok(Sent::ParentGone) };
    let parent_state = state_from_row(&row)?;
    let open = matches!(parent_state.status, OrderStatus::Armed | OrderStatus::PartiallyFilled) && !parent_state.synthetic;
    let running = store::load(&mut tx, parent).await.map_err(|e| internal("failed to load the algo", e))?.is_some_and(|a| a.state == store::State::Running);
    if !open || !running {
        return Ok(Sent::ParentGone);
    }
    // Never more than the parent has left after its working children.
    let working: f64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(leaves_qty), 0)::float8 FROM order_state \
         WHERE parent_order_id = $1 AND contingency = 'algo' AND status NOT IN ('filled', 'canceled', 'rejected', 'expired')",
    )
    .bind(parent)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| internal("failed to load the working children", e))?;
    // A claimed slice is answered first, so a repeat pass never reads as "waits".
    let claimed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM algo_slice WHERE order_id = $1 AND seq = $2)")
        .bind(parent)
        .bind(seq)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| internal("failed to read the slice", e))?;
    if claimed {
        return Ok(Sent::AlreadySent);
    }
    let free = parent_state.leaves_qty - working;
    if free <= EPS {
        return Ok(Sent::Waits);
    }
    if floor_to_lot(free, facts.lot_size) <= EPS {
        return Ok(Sent::Dust);
    }
    let qty = floor_to_lot(qty.min(free), facts.lot_size);
    if qty <= EPS {
        return Ok(Sent::Waits);
    }

    let Some(child_id) = store::claim_slice(&mut tx, parent, seq, due_at, qty, Some(price)).await.map_err(|e| internal("failed to claim the slice", e))?
    else {
        return Ok(Sent::AlreadySent);
    };
    let auth = AuthContext { principal_id: row.get("principal_id"), principal_code: ACTOR.to_string(), auth_method: AuthMethod::ApiKey, mfa: false };
    let portfolio_id = Uuid::parse_str(&parent_state.portfolio_id).map_err(|e| internal("bad portfolio id", e))?;
    let cmd = SubmitOrder {
        order_id: child_id.to_string(),
        client_order_id: format!("{parent}-s{seq}"),
        portfolio_id: parent_state.portfolio_id.clone(),
        account_id: parent_state.account_id.clone(),
        instrument_id: parent_state.instrument_id.clone(),
        side: parent_state.side,
        order_type: if market { OrderType::Market } else { OrderType::Limit },
        time_in_force: TimeInForce::Gtc,
        limit_price: (!market).then(|| cap.unwrap_or(price)),
        stop_price: None,
        trail_amount: None,
        trail_percent: None,
        quantity: qty,
        parent_order_id: Some(parent.to_string()),
        spread_price: false,
        reduce_only: false,
        post_only: false,
    };

    let refusal = refusal(state, &mut tx, &auth, portfolio_id, &cmd, &facts, parent, price, instrument_id).await?;
    if let Some(reason) = refusal {
        store::refuse_slice(&mut tx, parent, seq, &reason).await.map_err(|e| internal("failed to record the refusal", e))?;
        tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
        return Ok(Sent::Refused(reason));
    }

    let (child, events) = submitted_order(&auth, cmd)?;
    let link = Link { parent: Some(parent), contingency: Some(CONTINGENCY), ..Default::default() };
    insert_order_state(&mut tx, child_id, &child, auth.principal_id, &facts.route.broker_connection_code, &Origin::Api, &None, link).await?;
    let appended = OrderEventStore::append_on(&mut tx, child_id, 0, &events).await.map_err(|e| internal("failed to append order event", e))?;
    tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
    publish_appended(state.event_bus(), child_id, &events, &appended);

    match send_child(state, &auth, &child, facts, portfolio_id, instrument_id).await {
        Delivery::Taken | Delivery::Unconfirmed => Ok(Sent::Sent(child_id)),
        Delivery::Refused(reason) => {
            let reason = format!("venue refused the child: {reason}");
            let mut conn = pool.acquire().await.map_err(|e| internal("failed to get a connection", e))?;
            store::refuse_slice(&mut conn, parent, seq, &reason).await.map_err(|e| internal("failed to record the refusal", e))?;
            Ok(Sent::Refused(reason))
        }
    }
}

/// Sends a stored child to its venue.
async fn send_child(state: &AppState, auth: &AuthContext, child: &OrderAggregateState, facts: SendFacts, portfolio_id: Uuid, instrument_id: i64) -> Delivery {
    let child_id = Uuid::parse_str(&child.order_id).unwrap_or_default();
    let (broker_symbol, native_id) = facts.mapping.unwrap_or_default();
    let req = BrokerOrderRequest {
        order_id: child.order_id.clone(),
        symbol: broker_symbol.clone(),
        native_id,
        quantity: child.original_qty,
        side: child.side.as_str().to_string(),
        order_type: child.order_type.as_str().to_string(),
        time_in_force: child.time_in_force.as_str().to_string(),
        limit_price: child.limit_price,
        stop_price: None,
        external_account_ref: facts.route.external_account_ref,
        legs: vec![],
        reduce_only: false,
        post_only: false,
    };
    let route = (facts.route.broker_code.as_str(), facts.route.environment.as_str());
    deliver(state, auth, child_id, portfolio_id, instrument_id, route, &req, &broker_symbol, alerts::ORDER_NOT_SENT).await
}

/// Sends the children of `parent` that are stored but never reached a venue (a crash, or a send that
/// gave no answer). The scheduler calls it each pass, before the next slice. The parent row is locked first.
/// A running parent: the child is sent again. A parent that has ended: the child is canceled here.
/// Returns how many children it sent or canceled.
pub async fn resend_unrouted(state: &AppState, parent: Uuid) -> Result<usize, ApiError> {
    let pool = state.pool().clone();
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT order_id FROM order_state WHERE parent_order_id = $1 AND contingency = 'algo' AND status = 'submitted' \
         AND external_order_id IS NULL AND created_at < now() - interval '5 seconds' ORDER BY created_at",
    )
    .bind(parent)
    .fetch_all(&pool)
    .await
    .map_err(|e| internal("failed to load the unrouted children", e))?;
    let mut done = 0;
    for id in ids {
        let Some((account_id, instrument_id)) = sqlx::query_as::<_, (String, String)>("SELECT account_id::text, instrument_id FROM order_state WHERE order_id = $1")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .map_err(|e| internal("failed to load order state", e))?
        else {
            continue;
        };
        let account_id = Uuid::parse_str(&account_id).map_err(|e| internal("bad account id", e))?;
        let instrument_id: i64 = instrument_id.parse().map_err(|e| internal("bad instrument id", e))?;
        let facts = send_facts(&pool, account_id, instrument_id).await?;
        let adapter = state.registry().get(&facts.route.broker_code, &facts.route.environment);

        let mut tx = pool.begin().await.map_err(|e| internal("failed to start transaction", e))?;
        // The parent first, then the child.
        let parent_row = sqlx::query("SELECT status, synthetic FROM order_state WHERE order_id = $1 FOR UPDATE")
            .bind(parent)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| internal("failed to load order state", e))?;
        let parent_open = match parent_row {
            Some(r) => matches!(r.get::<String, _>("status").as_str(), "armed" | "partially_filled") && !r.get::<bool, _>("synthetic"),
            None => false,
        };
        let running = store::load(&mut tx, parent).await.map_err(|e| internal("failed to load the algo", e))?.is_some_and(|a| a.state == store::State::Running);
        let row = sqlx::query(&format!("SELECT {STATE_COLUMNS}, principal_id, external_order_id FROM order_state WHERE order_id = $1 FOR UPDATE"))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| internal("failed to load order state", e))?;
        let Some(row) = row else { continue };
        let child = state_from_row(&row)?;
        if child.status != OrderStatus::Submitted || row.get::<Option<String>, _>("external_order_id").is_some() {
            continue;
        }
        let auth = AuthContext { principal_id: row.get("principal_id"), principal_code: ACTOR.to_string(), auth_method: AuthMethod::ApiKey, mfa: false };
        let portfolio_id = Uuid::parse_str(&child.portfolio_id).map_err(|e| internal("bad portfolio id", e))?;
        if parent_open && running {
            tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
            // No adapter: leave it for the next pass.
            if adapter.is_some() && facts.mapping.is_some() {
                send_child(state, &auth, &child, facts, portfolio_id, instrument_id).await;
                done += 1;
            }
        } else {
            let (events, appended) = cancel_locally(&mut tx, child, Some("algo ended before the slice was sent".into()), ACTOR).await?;
            tx.commit().await.map_err(|e| internal("failed to commit transaction", e))?;
            publish_appended(state.event_bus(), id, &events, &appended);
            done += 1;
        }
    }
    Ok(done)
}

/// Why the child cannot go out, if it cannot: no venue mapping, or the risk gate says no.
/// The gate leaves out the parent's own exposure. It never holds.
#[allow(clippy::too_many_arguments)]
async fn refusal(
    state: &AppState,
    tx: &mut sqlx::PgConnection,
    auth: &AuthContext,
    portfolio_id: Uuid,
    cmd: &SubmitOrder,
    facts: &SendFacts,
    parent: Uuid,
    price: f64,
    instrument_id: i64,
) -> Result<Option<String>, ApiError> {
    if facts.mapping.is_none() {
        return Ok(Some(format!("slice not sent: no tradeable mapping for the instrument on {}", facts.route.broker_code)));
    }
    let gate_facts = GateFacts {
        quote_currency: &facts.quote_currency,
        rules: venue_rules(&facts.route.broker_code),
        contract_size: facts.contract_size,
        strategy_mark: state.marks().get(instrument_id),
        price: Ok(Some(price)),
        exclude_order: Some(parent),
        phase: crate::compliance::Phase::Trigger,
        instrument_class: &facts.instrument_class,
        asset_class: facts.asset_class.as_deref().unwrap_or_default(),
        grouped: false,
    };
    let rejection = gate_trigger(tx, state, auth, portfolio_id, cmd, gate_facts).await?;
    Ok(rejection.map(|r| {
        tracing::warn!(parent = %parent, code = %r.code, "algo slice refused by risk");
        gate_refusal("slice not sent", &r)
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::order_entry::tests::{set_threshold, stop_request, synthetic_world, CountingVenue};
    use crate::order_entry::{cancel_checked, submit};
    use chrono::Duration;
    use sqlx::PgPool;
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::Arc;

    pub(crate) struct W {
        pub(crate) state: AppState,
        pub(crate) me: AuthContext,
        pub(crate) pf: Uuid,
        pub(crate) venue: Arc<CountingVenue>,
        pub(crate) inst: i64,
        pub(crate) parent: Uuid,
    }

    /// A buy twap parent of 10 (mark 99 / 101, arrival 100), placed on a BYBIT portfolio.
    pub(crate) async fn world(suffix: &str) -> W {
        let (state, me, pf, inst, venue) = synthetic_world(suffix).await;
        state.calendars().set_for_test(Default::default());
        state.marks().set_at(inst, 99.0, 101.0, Utc::now());
        // Sets the base currency, so exposure limits can apply. The threshold is far away.
        set_threshold(state.pool(), pf, 1e12).await;
        let end = (Utc::now() + Duration::minutes(60)).to_rfc3339();
        let req = stop_request(
            pf,
            inst,
            serde_json::json!({ "side": "buy", "order_type": "market", "stop_price": null, "quantity": 10.0, "algo": { "kind": "twap", "end_at": end } }),
        );
        let parent = Uuid::parse_str(&req.order_id).unwrap();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        W { state, me, pf, venue, inst, parent }
    }

    async fn place(w: &W, seq: i32, qty: f64) -> Sent {
        place_slice(&w.state, w.parent, seq, Utc::now(), qty, Some(101.0)).await.unwrap()
    }

    pub(crate) async fn limit(pool: &PgPool, pf: Uuid, gross: f64) {
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_gross_exposure) VALUES ($1, $2)").bind(pf).bind(gross).execute(pool).await.unwrap();
    }

    async fn slice_rows(w: &W) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM algo_slice WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn child_rows(w: &W) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM order_state WHERE parent_order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn refused(w: &W, seq: i32) -> Option<String> {
        sqlx::query_scalar("SELECT refused FROM algo_slice WHERE order_id = $1 AND seq = $2").bind(w.parent).bind(seq).fetch_one(w.state.pool()).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_slice_becomes_a_limit_child_of_the_parent() {
        let w = world("AC1").await;
        let Sent::Sent(child) = place(&w, 1, 2.0).await else { panic!("not sent") };
        assert_eq!(child, Uuid::new_v5(&w.parent, &1i32.to_be_bytes()));
        type Row = (Option<Uuid>, Option<String>, String, String, Option<f64>, String, f64, String, Uuid, String);
        let row: Row = sqlx::query_as(
            "SELECT parent_order_id, contingency, side, order_type, limit_price::float8, time_in_force, original_qty::float8, \
                    client_order_id, portfolio_id, status \
             FROM order_state WHERE order_id = $1",
        )
        .bind(child)
        .fetch_one(w.state.pool())
        .await
        .unwrap();
        assert_eq!((row.0, row.1.as_deref(), row.2.as_str(), row.3.as_str()), (Some(w.parent), Some("algo"), "buy", "limit"));
        assert_eq!((row.4, row.5.as_str(), row.6), (Some(101.0), "gtc", 2.0));
        assert_eq!((row.7, row.8, row.9.as_str()), (format!("{}-s1", w.parent), w.pf, "routed"));
        let same: bool = sqlx::query_scalar(
            "SELECT c.account_id = p.account_id AND c.instrument_id = p.instrument_id FROM order_state c, order_state p WHERE c.order_id = $1 AND p.order_id = $2",
        )
        .bind(child)
        .bind(w.parent)
        .fetch_one(w.state.pool())
        .await
        .unwrap();
        assert!(same);
        assert_eq!((w.venue.0.load(SeqCst), w.venue.1.lock().unwrap().clone()), (1, vec!["limit".to_string()]));
        assert_eq!(refused(&w, 1).await, None);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn two_passes_send_one_child() {
        let w = world("AC2").await;
        let (a, b) = tokio::join!(place(&w, 1, 2.0), place(&w, 1, 2.0));
        let mut got = vec![a, b];
        got.sort_by_key(|s| matches!(s, Sent::AlreadySent));
        assert!(matches!(got[0], Sent::Sent(_)) && got[1] == Sent::AlreadySent, "{got:?}");
        assert_eq!((w.venue.0.load(SeqCst), child_rows(&w).await, slice_rows(&w).await), (1, 1, 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn restart_after_claim_does_not_resend() {
        let w = world("AC3").await;
        assert!(matches!(place(&w, 1, 2.0).await, Sent::Sent(_)));
        let again = crate::strategies::test_support::state(w.state.pool().clone());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", w.venue.clone());
        again.swap_registry(registry);
        let got = place_slice(&again, w.parent, 1, Utc::now(), 2.0, Some(101.0)).await.unwrap();
        assert_eq!(got, Sent::AlreadySent);
        assert_eq!((w.venue.0.load(SeqCst), child_rows(&w).await), (1, 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn child_refused_by_risk_is_not_sent() {
        let w = world("AC4").await;
        // The slice is worth 202. The limit is 150.
        limit(w.state.pool(), w.pf, 150.0).await;
        let Sent::Refused(reason) = place(&w, 1, 2.0).await else { panic!("not refused") };
        assert!(reason.contains("exposure"), "{reason}");
        assert_eq!((child_rows(&w).await, w.venue.0.load(SeqCst)), (0, 0));
        assert_eq!(refused(&w, 1).await, Some(reason));
        // The parent is untouched and the next slice is a new one.
        assert!(matches!(place(&w, 2, 0.5).await, Sent::Sent(_)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn child_gate_leaves_out_the_parent() {
        let w = world("AC5").await;
        // One slice (202) fits. The slice and the armed parent (about 1000) would not.
        limit(w.state.pool(), w.pf, 250.0).await;
        assert!(matches!(place(&w, 1, 2.0).await, Sent::Sent(_)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn child_is_never_held_for_approval() {
        let w = world("AC6").await;
        sqlx::query("UPDATE portfolio_approval SET threshold_notional = 50 WHERE portfolio_id = $1").bind(w.pf).execute(w.state.pool()).await.unwrap();
        let Sent::Sent(child) = place(&w, 1, 2.0).await else { panic!("not sent") };
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(child).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((status.as_str(), w.venue.0.load(SeqCst)), ("routed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn halted_portfolio_refuses_the_child_with_the_reason() {
        let w = world("AC7").await;
        crate::risk_kill::tighten(&w.state, w.pf, risk::TradingState::Halted, "pm").await.unwrap();
        let Sent::Refused(reason) = place(&w, 1, 2.0).await else { panic!("not refused") };
        assert!(reason.contains("trading_halted") || reason.contains("halted"), "{reason}");
        assert_eq!((child_rows(&w).await, w.venue.0.load(SeqCst), refused(&w, 1).await), (0, 0, Some(reason)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn three_refusals_cancel_the_algo() {
        let w = world("AC8").await;
        limit(w.state.pool(), w.pf, 150.0).await;
        for seq in 1..=3 {
            assert!(matches!(place(&w, seq, 2.0).await, Sent::Refused(_)));
        }
        let mut conn = w.state.pool().acquire().await.unwrap();
        assert_eq!(store::recent_refusals(&mut conn, w.parent, 3).await.unwrap(), 3);
        assert_eq!(store::next_seq(&mut conn, w.parent).await.unwrap(), 4);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_racing_a_slice_sends_nothing() {
        let w = world("AC9").await;
        cancel_checked(&w.state, &w.me, w.parent, None).await.unwrap();
        assert_eq!(place(&w, 1, 2.0).await, Sent::ParentGone);
        assert_eq!((slice_rows(&w).await, child_rows(&w).await, w.venue.0.load(SeqCst) % 100), (0, 0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stopped_algo_sends_nothing() {
        let w = world("AC10").await;
        let mut conn = w.state.pool().acquire().await.unwrap();
        store::set_state(&mut conn, w.parent, store::State::Canceled, Some("test")).await.unwrap();
        assert_eq!(place(&w, 1, 2.0).await, Sent::ParentGone);
        assert_eq!(slice_rows(&w).await, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn no_adapter_claims_nothing() {
        let w = world("AC11").await;
        w.state.swap_registry(gateway::adapter::BrokerRegistry::new());
        assert_eq!(place(&w, 1, 2.0).await, Sent::NoAdapter);
        assert_eq!((slice_rows(&w).await, child_rows(&w).await), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn no_price_waits_and_writes_nothing() {
        let w = world("AC12").await;
        let got = place_slice(&w.state, w.parent, 1, Utc::now(), 2.0, None).await.unwrap();
        assert_eq!((got, slice_rows(&w).await), (Sent::Waits, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_slice_never_exceeds_the_parent_minus_working_children() {
        let w = world("AC13").await;
        // 7 working, 10 in the parent: 3 left. A slice of 5 is cut to 3.
        assert!(matches!(place(&w, 1, 7.0).await, Sent::Sent(_)));
        assert!(matches!(place(&w, 2, 5.0).await, Sent::Sent(_)));
        let qty: f64 = sqlx::query_scalar("SELECT qty FROM algo_slice WHERE order_id = $1 AND seq = 2").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(qty, 3.0);
        // Nothing left: wait, write nothing.
        assert_eq!(place(&w, 3, 1.0).await, Sent::Waits);
        assert_eq!(slice_rows(&w).await, 2);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_slice_rounds_down_to_the_lot() {
        let w = world("AC14").await;
        sqlx::query("UPDATE instrument SET lot_size = 0.5 WHERE id = $1").bind(w.inst).execute(w.state.pool()).await.unwrap();
        assert!(matches!(place(&w, 1, 2.3).await, Sent::Sent(_)));
        let qty: f64 = sqlx::query_scalar("SELECT qty FROM algo_slice WHERE order_id = $1 AND seq = 1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(qty, 2.0);
    }

    struct Venue(fn() -> gateway::adapter::BrokerError);

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for Venue {
        async fn submit_order(&self, _: &BrokerOrderRequest) -> Result<gateway::adapter::BrokerOrderResponse, gateway::adapter::BrokerError> {
            Err((self.0)())
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), gateway::adapter::BrokerError> {
            Ok(())
        }
    }

    fn use_venue(w: &W, v: Venue) {
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", Arc::new(v));
        w.state.swap_registry(registry);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unconfirmed_send_keeps_the_child_and_alerts_once() {
        let w = world("AC15").await;
        use_venue(&w, Venue(|| gateway::adapter::BrokerError::Network("down".into())));
        let Sent::Sent(child) = place(&w, 1, 2.0).await else { panic!("not sent") };
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(child).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(status, "submitted");
        let key = format!("order_not_sent:{child}");
        let alerts: i64 = sqlx::query_scalar("SELECT count(*) FROM alert WHERE dedupe_key = $1").bind(&key).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(alerts, 1);
        // The slice is claimed: a second pass sends nothing.
        assert_eq!(place(&w, 1, 2.0).await, Sent::AlreadySent);
        assert_eq!(child_rows(&w).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_venue_refusal_counts_as_a_refused_slice() {
        let w = world("AC16").await;
        use_venue(&w, Venue(|| gateway::adapter::BrokerError::BrokerRejected("bad price".into())));
        let Sent::Refused(reason) = place(&w, 1, 2.0).await else { panic!("not refused") };
        assert!(reason.contains("bad price"), "{reason}");
        assert_eq!(refused(&w, 1).await, Some(reason));
    }

    async fn age(w: &W) {
        sqlx::query("UPDATE order_state SET created_at = now() - interval '1 minute' WHERE parent_order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
    }

    async fn child_status(w: &W, child: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(child).fetch_one(w.state.pool()).await.unwrap()
    }

    /// A child stored but not at the venue: the send gave no answer.
    async fn stuck_child(w: &W) -> Uuid {
        use_venue(w, Venue(|| gateway::adapter::BrokerError::Network("down".into())));
        let Sent::Sent(child) = place(w, 1, 2.0).await else { panic!("not sent") };
        assert_eq!(child_status(w, child).await, "submitted");
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", w.venue.clone());
        w.state.swap_registry(registry);
        child
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unrouted_child_is_sent_once_by_the_resend() {
        let w = world("AC17").await;
        let child = stuck_child(&w).await;
        // A child that is too new is left alone: its own send may still be running.
        assert_eq!(resend_unrouted(&w.state, w.parent).await.unwrap(), 0);
        age(&w).await;
        assert_eq!(resend_unrouted(&w.state, w.parent).await.unwrap(), 1);
        assert_eq!((child_status(&w, child).await.as_str(), w.venue.0.load(SeqCst)), ("routed", 1));
        assert_eq!(resend_unrouted(&w.state, w.parent).await.unwrap(), 0);
        assert_eq!((w.venue.0.load(SeqCst), child_rows(&w).await), (1, 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unrouted_child_of_an_ended_algo_is_canceled_locally() {
        let w = world("AC18").await;
        let child = stuck_child(&w).await;
        age(&w).await;
        let mut conn = w.state.pool().acquire().await.unwrap();
        store::set_state(&mut conn, w.parent, store::State::Canceled, Some("test")).await.unwrap();
        assert_eq!(resend_unrouted(&w.state, w.parent).await.unwrap(), 1);
        assert_eq!((child_status(&w, child).await.as_str(), w.venue.0.load(SeqCst)), ("canceled", 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn rejected_children_count_as_refusals_without_the_slice_mark() {
        let w = world("AC19").await;
        for seq in 1..=3 {
            assert!(matches!(place(&w, seq, 1.0).await, Sent::Sent(_)));
        }
        let mut conn = w.state.pool().acquire().await.unwrap();
        assert_eq!(store::recent_refusals(&mut conn, w.parent, 3).await.unwrap(), 0);
        // The venue rejected them; the slice mark was never written.
        sqlx::query("UPDATE order_state SET status = 'rejected' WHERE parent_order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(store::recent_refusals(&mut conn, w.parent, 3).await.unwrap(), 3);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn less_than_one_lot_left_is_dust() {
        let w = world("AC20").await;
        sqlx::query("UPDATE instrument SET lot_size = 4 WHERE id = $1").bind(w.inst).execute(w.state.pool()).await.unwrap();
        assert!(matches!(place(&w, 1, 8.0).await, Sent::Sent(_)));
        // 2 are left: below one lot. A claimed slice still answers AlreadySent first.
        assert_eq!(place(&w, 2, 4.0).await, Sent::Dust);
        assert_eq!(place(&w, 1, 8.0).await, Sent::AlreadySent);
        assert_eq!(slice_rows(&w).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_repeat_pass_on_a_full_parent_is_already_sent_not_waits() {
        let w = world("AC21").await;
        assert!(matches!(place(&w, 1, 10.0).await, Sent::Sent(_)));
        assert_eq!(place(&w, 1, 10.0).await, Sent::AlreadySent);
        assert_eq!(place(&w, 2, 1.0).await, Sent::Waits);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_child_fill_between_two_slices() {
        let w = world("AC22").await;
        let Sent::Sent(child) = place(&w, 1, 4.0).await else { panic!("not sent") };
        // The child fills in full through the ingest path: the parent leaves go 10 -> 6.
        let (conn, account_ref, symbol): (String, Option<String>, String) = sqlx::query_as(
            "SELECT o.broker_connection_code, a.external_account_ref, i.symbol FROM order_state o \
             JOIN account a ON a.id = o.account_id JOIN instrument i ON i.id::text = o.instrument_id WHERE o.order_id = $1",
        )
        .bind(child)
        .fetch_one(w.state.pool())
        .await
        .unwrap();
        let fill = gateway::venue_event::VenueFill {
            exec_id: format!("x-{child}"),
            venue_order_id: "v-ac22".into(),
            client_order_id: Some(child.to_string()),
            account_ref: account_ref.unwrap_or_default(),
            symbol,
            buy: true,
            qty: 4.0,
            price: 101.0,
            fee: None,
            executed_at: None,
        };
        crate::ingest::apply::ingest(w.state.pool(), w.state.event_bus(), &conn, gateway::venue_event::VenueEvent::Fill(fill), None).await.unwrap();
        let leaves: f64 = sqlx::query_scalar("SELECT leaves_qty::float8 FROM order_state WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(leaves, 6.0);
        assert!(matches!(place(&w, 2, 7.0).await, Sent::Sent(_)));
        let qty: f64 = sqlx::query_scalar("SELECT qty FROM algo_slice WHERE order_id = $1 AND seq = 2").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(qty, 6.0);
    }
}
