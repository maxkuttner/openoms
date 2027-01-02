//! Kill, Enable and Flatten, and the cancels that follow a session's end.
//!
//! None of these needs the strategy's cooperation: the OMS cancels through its
//! own venue connections, as the strategy's principal, on the one order path.

use serde::Serialize;
use sqlx::Row;
use tracing::{info, warn};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::domain::orders::state::{OrderSide, OrderType, TimeInForce};
use crate::handlers::{ApiError, SubmitOrderRequest};
use crate::order_entry::{self, Origin};

use super::guard::{self, MarkLookup};
use super::session::{auth, session_key};
use super::Strategy;

/// What a control action did, for the cockpit.
#[derive(Debug, Default, Serialize, utoipa::ToSchema)]
pub struct ControlReport {
    pub cancelled: usize,
    pub cancel_failures: Vec<String>,
    pub flatten_orders: usize,
    pub skipped: Vec<String>,
}

/// The closing order for a position: opposite side, its whole size, priced at
/// the band's edge on the aggressive side.
pub fn flatten_order(net_qty: f64, mid: f64, band_pct: f64) -> (OrderSide, f64, f64) {
    if net_qty > 0.0 {
        (OrderSide::Sell, net_qty, mid * (100.0 - band_pct) / 100.0)
    } else {
        (OrderSide::Buy, -net_qty, mid * (100.0 + band_pct) / 100.0)
    }
}

/// Cancel each order as `who`. `check_grants` false is for the kill switch,
/// which cancels orders its actor holds no cancel grant for.
/// A child cancel of an algo parent that failed goes in the failures.
/// `asked` holds the orders that got a cancel already (the kill lists twice): they are skipped,
/// and the orders and algo children cancelled here are added.
pub(crate) async fn cancel_each(
    state: &AppState,
    who: &AuthContext,
    ids: Vec<Uuid>,
    reason: &str,
    check_grants: bool,
    asked: &mut std::collections::HashSet<Uuid>,
) -> (usize, Vec<String>) {
    let (mut cancelled, mut failures) = (0, Vec::new());
    for order_id in ids {
        if asked.contains(&order_id) {
            continue;
        }
        let reason = Some(reason.to_string());
        let done = if check_grants {
            order_entry::cancel_with_warnings(state, who, order_id, reason).await
        } else {
            order_entry::cancel_full(state, who, order_id, reason).await
        };
        match done {
            Ok(done) => {
                cancelled += 1;
                asked.insert(order_id);
                asked.extend(done.children);
                failures.extend(done.warnings);
            }
            Err(e) => failures.push(format!("{order_id}: {}", e.message)),
        }
    }
    (cancelled, failures)
}

/// Cancel the strategy's working orders; Flatten's own orders stay when
/// `keep_flatten`.
pub async fn cancel_open(state: &AppState, strategy: &Strategy, keep_flatten: bool, reason: &str) -> ControlReport {
    let mut report = ControlReport::default();
    // List under the strategy row's lock, which every submit holds through
    // its first transaction: an order already past its checks is listed, and
    // one that is not yet sees the new state or the ended session.
    let open: Result<Vec<Uuid>, sqlx::Error> = async {
        let mut tx = state.pool().begin().await?;
        sqlx::query("SELECT 1 FROM strategy WHERE code = $1 FOR UPDATE").bind(&strategy.code).execute(&mut *tx).await?;
        let ids = sqlx::query_scalar::<_, Uuid>(
            "SELECT order_id FROM order_state WHERE portfolio_id = $1 \
               AND status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval') \
               AND NOT ($2 AND origin = 'FLATTEN')",
        )
        .bind(strategy.portfolio_id)
        .bind(keep_flatten)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ids)
    }
    .await;
    let open = match open {
        Ok(ids) => ids,
        Err(e) => {
            report.cancel_failures.push(format!("could not list open orders: {e}"));
            return report;
        }
    };
    let (cancelled, failures) = cancel_each(state, &auth(strategy), open, reason, true, &mut Default::default()).await;
    report.cancelled = cancelled;
    report.cancel_failures.extend(failures);
    info!(strategy = %strategy.code, cancelled = report.cancelled, failures = report.cancel_failures.len(), %reason, "strategy: open orders cancelled");
    report
}

async fn set_state(state: &AppState, code: &str, trading_state: &str, rest_enabled: bool) -> Result<Strategy, ApiError> {
    let done = sqlx::query("UPDATE strategy SET state = $2, rest_enabled = $3, updated_at = now() WHERE code = $1")
        .bind(code)
        .bind(trading_state)
        .bind(rest_enabled)
        .execute(state.pool())
        .await
        .map_err(|e| ApiError { status: axum::http::StatusCode::INTERNAL_SERVER_ERROR, message: format!("could not set strategy state: {e}") })?;
    if done.rows_affected() == 0 {
        return Err(ApiError { status: axum::http::StatusCode::NOT_FOUND, message: "strategy not found".into() });
    }
    state.strategies().reload(state.pool()).await.map_err(|e| ApiError {
        status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("could not reload strategies: {e}"),
    })?;
    state.strategies().by_code(code).ok_or(ApiError { status: axum::http::StatusCode::NOT_FOUND, message: "strategy not found".into() })
}

/// Halt, stop REST, cancel every open order, log the session out.
pub async fn kill(state: &AppState, code: &str) -> Result<ControlReport, ApiError> {
    let strategy = set_state(state, code, "HALTED", false).await?;
    let report = cancel_open(state, &strategy, false, "strategy killed").await;
    state.fix_sessions().logout(&session_key(&strategy), "killed");
    Ok(report)
}

/// Halt for the owner's kill switch: cancel every open order. REST and the
/// FIX session stay as they are, like the other kill scopes. The owner
/// resumes with `enable`.
pub(crate) async fn halt_for_kill(state: &AppState, code: &str) -> Result<ControlReport, ApiError> {
    let rest_enabled = state.strategies().by_code(code).map_or(true, |s| s.rest_enabled);
    let strategy = set_state(state, code, "HALTED", rest_enabled).await?;
    Ok(cancel_open(state, &strategy, false, "kill switch").await)
}

pub async fn enable(state: &AppState, code: &str) -> Result<(), ApiError> {
    super::admin::require_responsible(state.pool(), code).await?;
    let strategy = set_state(state, code, "ACTIVE", true).await?;
    state.fix_sessions().enable(&session_key(&strategy));
    Ok(())
}

/// Kill, but leave the strategy reducing only, then close every position
/// with a limit order inside the price band.
pub async fn flatten(state: &AppState, code: &str) -> Result<ControlReport, ApiError> {
    let strategy = set_state(state, code, "REDUCING", false).await?;
    let mut report = cancel_open(state, &strategy, false, "strategy flattened").await;
    state.fix_sessions().logout(&session_key(&strategy), "flattened");

    let plan = FlattenPlan {
        who: &auth(&strategy),
        portfolio_id: strategy.portfolio_id,
        band: strategy.price_band_pct,
        md_owner: guard::md_owner(&strategy.code),
        client_order_id: format!("flatten-{}", strategy.code),
        kill: false,
    };
    let (sent, skipped) = flatten_positions(state, &plan).await?;
    report.flatten_orders = sent;
    report.skipped.extend(skipped);
    Ok(report)
}

/// Who closes a portfolio's positions, and how.
pub(crate) struct FlattenPlan<'a> {
    pub who: &'a AuthContext,
    pub portfolio_id: Uuid,
    /// The price band in percent. None: no order can be priced.
    pub band: Option<f64>,
    pub md_owner: String,
    pub client_order_id: String,
    /// The kill switch sends these: its scope is the authority, not a trade grant.
    pub kill: bool,
}

/// Close every open position of the portfolio with a limit order at the
/// band's edge, through the normal order path. Returns the orders sent and
/// the positions skipped, each with its reason.
pub(crate) async fn flatten_positions(state: &AppState, plan: &FlattenPlan<'_>) -> Result<(usize, Vec<String>), ApiError> {
    let (mut sent, mut skipped) = (0, Vec::new());
    let positions = sqlx::query(
        "SELECT p.instrument_id, p.net_qty::double precision AS net_qty, i.id, i.symbol, i.instrument_class, i.asset_class, i.venue \
         FROM position p JOIN instrument i ON i.id::text = p.instrument_id \
         WHERE p.portfolio_id = $1 AND p.net_qty <> 0",
    )
    .bind(plan.portfolio_id)
    .fetch_all(state.pool())
    .await
    .map_err(|e| ApiError { status: axum::http::StatusCode::INTERNAL_SERVER_ERROR, message: format!("could not read positions: {e}") })?;

    for row in positions {
        let inst = dataprovider::InstrumentRef {
            id: row.get("id"),
            symbol: row.get("symbol"),
            instrument_class: row.get("instrument_class"),
            asset_class: row.get("asset_class"),
            venue: row.get("venue"),
        };
        let net_qty: f64 = row.get("net_qty");
        let Some(band) = plan.band else {
            skipped.push(format!("{}: no price band set", inst.symbol));
            continue;
        };
        let lookup = guard::reference_mark(
            state.marks(),
            &state.market_data().handle(),
            &plan.md_owner,
            &inst,
            guard::covered(&inst),
            guard::HOLD_FOR_MARK,
        )
        .await;
        let MarkLookup::Live(mark) = lookup else {
            skipped.push(format!("{}: no reference price", inst.symbol));
            continue;
        };
        let account: Option<Uuid> = sqlx::query_scalar(
            "SELECT account_id FROM order_state WHERE portfolio_id = $1 AND instrument_id = $2 AND cum_qty > 0 \
             ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(plan.portfolio_id)
        .bind(inst.id.to_string())
        .fetch_optional(state.pool())
        .await
        .unwrap_or(None);
        let Some(account) = account else {
            skipped.push(format!("{}: no account has traded it", inst.symbol));
            continue;
        };
        let (side, quantity, limit) = flatten_order(net_qty, mark.mid(), band);
        let req = SubmitOrderRequest {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: plan.client_order_id.clone(),
            portfolio_id: plan.portfolio_id.to_string(),
            account_id: Some(account.to_string()),
            instrument_id: Some(inst.id.to_string()),
            symbol: None,
            venue: None,
            side,
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::Gtc,
            limit_price: Some(limit),
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity,
            reduce_only: false,
            post_only: false,
            contingency: None,
            allocation: None,
            algo: None,
        };
        let sent_order = if plan.kill {
            order_entry::submit_kill_flatten(state, plan.who, req).await
        } else {
            order_entry::submit(state, plan.who, req, Origin::Flatten).await
        };
        match sent_order {
            Ok(_) => sent += 1,
            Err(e) => skipped.push(format!("{}: {}", inst.symbol, e.message)),
        }
    }
    Ok((sent, skipped))
}

/// A strategy's FIX session ended: cancel its working orders (Flatten's stay)
/// and stop pricing what only it wanted.
pub async fn on_session_end(state: &AppState, strategy: &Strategy) -> ControlReport {
    let report = cancel_open(state, strategy, true, "FIX session ended").await;
    state.market_data().handle().unsubscribe_owner(&guard::md_owner(&strategy.code));
    report
}

/// At boot no strategy has a session, so none may have working orders
/// (Flatten's excepted).
pub async fn boot_recovery(state: &AppState) {
    for strategy in state.strategies().all().iter() {
        let report = cancel_open(state, strategy, true, "OMS restarted").await;
        if !report.cancel_failures.is_empty() {
            warn!(strategy = %strategy.code, failures = ?report.cancel_failures, "strategy: some open orders were not cancelled at boot");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leftover orders are cancelled before strategies can log on again, so a
    /// fast reconnect's new orders are never taken for leftovers.
    #[test]
    fn boot_recovery_runs_before_the_acceptor_opens() {
        let main = include_str!("../main.rs");
        let recovery = main.find("strategies::control::boot_recovery(&state)").expect("boot recovery is called");
        let acceptor = main.find("state.fix_sessions().start(").expect("the acceptor is started");
        assert!(recovery < acceptor);
    }

    #[test]
    fn flatten_sells_a_long_at_the_lower_band_edge() {
        assert_eq!(flatten_order(2.0, 100.0, 5.0), (OrderSide::Sell, 2.0, 95.0));
    }

    #[test]
    fn flatten_buys_a_short_at_the_upper_band_edge() {
        assert_eq!(flatten_order(-3.0, 100.0, 5.0), (OrderSide::Buy, 3.0, 105.0));
    }

    /// Boot recovery cancels every strategy's open orders in the database, so
    /// these tests, which each seed open orders, must not run at the same time.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn setup() -> (sqlx::PgPool, String, AppState, Uuid, Uuid) {
        use crate::strategies::test_support as t;
        let pool = t::dev_pool().await;
        let code = t::seed_strategy(&pool).await;
        let state = t::state(pool.clone());
        state.strategies().reload(&pool).await.unwrap();
        let api = t::seed_open_order(&pool, &code, "API").await;
        let flat = t::seed_open_order(&pool, &code, "FLATTEN").await;
        (pool, code, state, api, flat)
    }

    async fn teardown(pool: &sqlx::PgPool, code: &str) {
        crate::strategies::test_support::drop_orders(pool, code).await;
        crate::strategies::test_support::drop_strategy(pool, code).await;
    }

    /// Against the shared dev DB.
    #[tokio::test]
    #[ignore]
    async fn a_dropped_session_cancels_everything_but_flatten_orders() {
        use crate::strategies::test_support::order_status;
        let _serial = SERIAL.lock().await;
        let (pool, code, state, api, flat) = setup().await;
        let strategy = state.strategies().by_code(&code).unwrap();
        let report = on_session_end(&state, &strategy).await;
        assert_eq!(report.cancelled, 1, "{:?}", report.cancel_failures);
        assert_eq!(order_status(&pool, api).await, "canceled");
        assert_eq!(order_status(&pool, flat).await, "submitted");
        teardown(&pool, &code).await;
    }

    /// Against the shared dev DB.
    #[tokio::test]
    #[ignore]
    async fn kill_halts_cancels_and_logs_out() {
        use crate::strategies::test_support::order_status;
        let _serial = SERIAL.lock().await;
        let (pool, code, state, api, flat) = setup().await;
        let report = kill(&state, &code).await.unwrap();
        assert_eq!(report.cancelled, 2, "{:?}", report.cancel_failures);
        assert_eq!((order_status(&pool, api).await, order_status(&pool, flat).await), ("canceled".into(), "canceled".into()));
        let s = state.strategies().by_code(&code).unwrap();
        assert_eq!((s.state, s.rest_enabled), (crate::domain::orders::risk::TradingState::Halted, false));
        teardown(&pool, &code).await;
    }

    /// Against the shared dev DB.
    #[tokio::test]
    #[ignore]
    async fn boot_recovery_cancels_open_strategy_orders() {
        use crate::strategies::test_support::order_status;
        let _serial = SERIAL.lock().await;
        let (pool, code, state, api, flat) = setup().await;
        boot_recovery(&state).await;
        assert_eq!(order_status(&pool, api).await, "canceled");
        assert_eq!(order_status(&pool, flat).await, "submitted");
        teardown(&pool, &code).await;
    }

    /// A Flatten order at the band's edge passes the band check it is sent through.
    #[test]
    fn a_flatten_price_is_inside_the_band() {
        for mid in [0.0371, 1.2345, 99.99, 61_234.56] {
            for net in [1.0, -1.0] {
                let (_, _, px) = flatten_order(net, mid, 5.0);
                assert!(guard::check_price_band(Some(px), mid, 5.0).is_ok(), "mid {mid} net {net} px {px}");
            }
        }
    }
}
