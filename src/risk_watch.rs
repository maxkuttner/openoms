//! Daily-loss watcher. A new mark or fill wakes it. It also checks every 30 s.
//! A breach sets the portfolio state, writes a `risk_event` and raises an
//! alert. It never loosens a state and never resumes by itself.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};
use risk::{daily_loss_breached, TradingState};
use serde_json::json;
use sqlx::Row;
use tokio::sync::Notify;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::alerts::{self, NewAlert};
use crate::app_state::AppState;
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::portfolio_risk;

const TICK: Duration = Duration::from_secs(30);
const DEBOUNCE: Duration = Duration::from_secs(1);

pub(crate) const JOB: JobSpec = JobSpec {
    name: "risk_watch",
    title: "Daily loss watch",
    description: "Checks the daily loss limit of each portfolio.",
    schedule: Schedule::OnEvent { fallback: TICK },
};

/// Wakes the watcher. Cheap: no await, no lock.
#[derive(Clone, Default)]
pub struct Poke(Arc<Notify>);

impl Poke {
    #[cfg(test)]
    pub async fn notified(&self) {
        self.0.notified().await
    }

    pub fn poke(&self) {
        self.0.notify_one();
    }

    /// Wait for a poke, or until `tick` ends.
    pub async fn wait(&self, tick: Duration) {
        let _ = tokio::time::timeout(tick, self.0.notified()).await;
    }

    /// Take a poke that is already waiting.
    pub async fn drain(&self) {
        let _ = tokio::time::timeout(Duration::ZERO, self.0.notified()).await;
    }
}

/// Run the watcher for good. A panic in `run` would end its task without a
/// sound, and the limit would stop working. So restart it after a short wait.
pub async fn supervise(state: AppState, poke: Poke) {
    loop {
        match tokio::spawn(run(state.clone(), poke.clone())).await {
            Ok(()) => return,
            Err(e) => {
                error!(error = %e, "risk watch stopped; restarting in 5 s");
                registry::panicked(JOB.name, &e.to_string());
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// True at most once a minute for each portfolio and kind. Keeps a repeating
/// fault from filling the log.
pub(crate) fn log_due(portfolio_id: Uuid, kind: &'static str) -> bool {
    static LAST: OnceLock<Mutex<HashMap<(Uuid, &'static str), Instant>>> = OnceLock::new();
    let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    match last.get(&(portfolio_id, kind)) {
        Some(at) if now.duration_since(*at) < Duration::from_secs(60) => false,
        _ => {
            last.insert((portfolio_id, kind), now);
            true
        }
    }
}

/// Wait for a poke or the tick, wait 1 s so a burst makes one pass, check
/// every portfolio that has a daily-loss limit.
pub async fn run(state: AppState, poke: Poke) {
    registry::register(&JOB);
    loop {
        let _ = tokio::time::timeout(TICK, poke.0.notified()).await;
        tokio::time::sleep(DEBOUNCE).await;
        // A poke during the wait is covered by the pass below.
        let _ = tokio::time::timeout(Duration::ZERO, poke.0.notified()).await;
        registry::run(JOB.name, || check_all(&state)).await;
    }
}

/// The pass: check every portfolio that has a daily-loss limit.
async fn check_all(state: &AppState) -> Pass {
    let today = Utc::now().date_naive();
    let ids: Vec<Uuid> = match sqlx::query_scalar("SELECT portfolio_id FROM portfolio_limit WHERE max_daily_loss IS NOT NULL")
        .fetch_all(state.pool())
        .await
    {
        Ok(ids) => ids,
        Err(e) => {
            error!(error = %e, "risk watch: cannot list portfolios");
            return pass_of(0, Some(e.to_string()));
        }
    };
    let mut tripped = 0;
    let mut first_error = None;
    for id in ids {
        match check_portfolio(state, id, today).await {
            Ok(Some(new)) => {
                tripped += 1;
                warn!(portfolio_id = %id, state = portfolio_risk::state_str(new), "daily loss limit tripped")
            }
            Ok(None) => {}
            Err(e) => {
                if log_due(id, "check") {
                    error!(portfolio_id = %id, error = %e, "risk watch: check failed");
                }
                first_error.get_or_insert(e.to_string());
            }
        }
    }
    pass_of(tripped, first_error)
}

/// An error fails the pass; else a trip is work; else the pass is idle.
fn pass_of(tripped: usize, first_error: Option<String>) -> Pass {
    match (first_error, tripped) {
        (Some(e), _) => Pass::failed(e),
        (None, 0) => Pass::Idle,
        (None, n) => Pass::done(format!("{n} limit(s) tripped")),
    }
}

/// Check one portfolio. Returns the new state when the limit tripped.
/// No limit, no base currency, a waiver for `today` or a state that is
/// already as strict: nothing happens. A position without a price is not a loss.
pub async fn check_portfolio(
    state: &AppState,
    portfolio_id: Uuid,
    today: NaiveDate,
) -> Result<Option<TradingState>, sqlx::Error> {
    let mut conn = state.pool().acquire().await?;
    let risk = portfolio_risk::load(&mut conn, portfolio_id).await?;
    let (Some(max), Some(currency)) = (risk.limits.max_daily_loss, risk.base_currency.clone()) else {
        return Ok(None);
    };
    let Some(rule) = portfolio_risk::loss_rule(&mut conn, portfolio_id).await? else { return Ok(None) };
    if rule.waived_on == Some(today) || risk.state.strictest(rule.action) == risk.state {
        return Ok(None);
    }
    drop(conn);

    // The same Day P&L as the Positions page, in the base currency.
    // Positions in the base currency only: limits are not FX-converted yet.
    let positions = crate::handlers::load_positions(state, portfolio_id)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.message))?
        .positions;
    let totals = crate::positions::totals(&positions, None);
    let base = totals.currencies.iter().find(|c| c.currency == currency);
    let day_pnl = base.map_or(0.0, |c| c.day_pnl);
    // A position without a price or a previous close can hide a loss.
    if base.is_some_and(|c| c.day_pnl_missing > 0 || c.unpriced > 0) && log_due(portfolio_id, "unpriced") {
        warn!(portfolio_id = %portfolio_id, "daily loss check: some positions have no Day P&L");
    }
    if !daily_loss_breached(day_pnl, Some(max)) {
        return Ok(None);
    }

    trip(state, portfolio_id, today, day_pnl).await
}

/// True when the portfolio's daily loss limit is breached right now, waiver
/// or not. A resume asks this, to know if it must waive the limit.
pub async fn breached_now(state: &AppState, portfolio_id: Uuid) -> Result<bool, sqlx::Error> {
    let mut conn = state.pool().acquire().await?;
    let risk = portfolio_risk::load(&mut conn, portfolio_id).await?;
    drop(conn);
    let (Some(max), Some(currency)) = (risk.limits.max_daily_loss, risk.base_currency) else { return Ok(false) };
    let positions = crate::handlers::load_positions(state, portfolio_id)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.message))?
        .positions;
    let totals = crate::positions::totals(&positions, None);
    let day_pnl = totals.currencies.iter().find(|c| c.currency == currency).map_or(0.0, |c| c.day_pnl);
    Ok(daily_loss_breached(day_pnl, Some(max)))
}

/// Set the state for a breach. The checks above ran without a lock, so read
/// the limit and the waiver again under the lock.
async fn trip(
    state: &AppState,
    portfolio_id: Uuid,
    today: NaiveDate,
    day_pnl: f64,
) -> Result<Option<TradingState>, sqlx::Error> {
    // Lock order: the portfolio row only, and nothing after it. Order entry
    // holds this row FOR SHARE first, then its other locks. So the two cannot
    // deadlock: a trip waits for orders in flight.
    let mut tx = state.pool().begin().await?;
    let row = sqlx::query("SELECT trading_state, state_scope FROM portfolio WHERE id = $1 FOR UPDATE")
        .bind(portfolio_id)
        .fetch_one(&mut *tx)
        .await?;
    let current = portfolio_risk::parse_state(&row.get::<String, _>("trading_state"))?;
    let risk = portfolio_risk::load(&mut tx, portfolio_id).await?;
    let (Some(max), Some(currency)) = (risk.limits.max_daily_loss, risk.base_currency) else { return Ok(None) };
    let Some(rule) = portfolio_risk::loss_rule(&mut tx, portfolio_id).await? else { return Ok(None) };
    if rule.waived_on == Some(today) || !daily_loss_breached(day_pnl, Some(max)) {
        return Ok(None);
    }
    let new = current.strictest(rule.action);
    if new == current {
        return Ok(None);
    }
    // An existing scope stays: a limit trip must not make a kill easier to lift.
    let old_scope: Option<String> = row.get("state_scope");
    let scope = old_scope.as_deref().unwrap_or("limit");
    portfolio_risk::set_state(&mut tx, portfolio_id, new, Some(scope)).await?;
    sqlx::query(
        "INSERT INTO risk_event (action, scope, portfolio_id, detail) VALUES ('limit_trip', 'limit', $1, $2)",
    )
    .bind(portfolio_id)
    .bind(format!("day P&L {day_pnl:.2} {currency}, limit {max:.2}: {}", portfolio_risk::state_str(new)))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    info!(portfolio_id = %portfolio_id, day_pnl, max, "daily loss limit reached");

    // One alert per portfolio per UTC day (the dedupe key). A failure here
    // must not hide the trip: the state is already set.
    let alert = NewAlert {
        kind: alerts::DAILY_LOSS,
        portfolio_id,
        instrument_id: None,
        dedupe_key: format!("daily_loss:{portfolio_id}:{today}"),
        payload: json!({
            "day_pnl": day_pnl,
            "max_daily_loss": max,
            "currency": currency,
            "state": portfolio_risk::state_str(new),
        }),
    };
    if let Err(e) = alerts::raise(state.pool(), alert).await {
        error!(portfolio_id = %portfolio_id, error = %e, "risk watch: cannot raise the alert");
    }
    Ok(Some(new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz_schema_tests::migrated_db;
    use crate::marks::MarkStore;
    use crate::strategies::test_support::state;
    use chrono::Duration as Days;
    use sqlx::PgPool;

    #[test]
    fn risk_watch_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(0, None), Pass::Idle);
        assert_eq!(pass_of(2, None), Pass::Done("2 limit(s) tripped".into()));
        assert_eq!(pass_of(0, Some("db down".into())), Pass::Failed("db down".into()));
        // A check error fails the pass even when another portfolio tripped.
        assert_eq!(pass_of(1, Some("db down".into())), Pass::Failed("db down".into()));
    }

    #[tokio::test]
    async fn mark_set_pokes_the_watcher() {
        let poke = Poke::default();
        let marks = MarkStore::with_pokes(vec![poke.clone()]);
        marks.set(1, 99.0, 101.0, None, "TEST", false);
        tokio::time::timeout(Duration::from_millis(200), poke.0.notified()).await.expect("poked");
    }

    struct World {
        state: AppState,
        pool: PgPool,
        portfolio: Uuid,
        instrument: i64,
    }

    /// A portfolio long 10 of one instrument, previous close 100, mark 100.
    async fn world(base: Option<&str>, max_loss: f64, action: &str) -> World {
        let pool = migrated_db().await;
        let state = state(pool.clone());
        state.calendars().set_for_test(Default::default());
        let portfolio = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status, base_currency) VALUES ($1, $2, $2, 'ACTIVE', $3)")
            .bind(portfolio)
            .bind(format!("rw-{}", portfolio.simple()))
            .bind(base)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_daily_loss, breach_action) VALUES ($1, $2, $3)")
            .bind(portfolio)
            .bind(max_loss)
            .bind(action)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO currency (code, name) VALUES ('USD', 'US dollar') ON CONFLICT DO NOTHING")
            .execute(&pool)
            .await
            .ok();
        let venue: String = sqlx::query_scalar("SELECT code FROM venue ORDER BY code LIMIT 1").fetch_one(&pool).await.unwrap();
        let instrument: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ('RW1', $1, 'RW1', 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(venue)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost) VALUES ($1, $2, 10, 100)")
            .bind(portfolio)
            .bind(instrument.to_string())
            .execute(&pool)
            .await
            .unwrap();
        let prev = crate::pricing::previous_session(None, Utc::now()).expect("previous session");
        sqlx::query("INSERT INTO daily_close (instrument_id, session_date, price, kind, source) VALUES ($1, $2, 100, 'official_close', 'TEST')")
            .bind(instrument)
            .bind(prev)
            .execute(&pool)
            .await
            .unwrap();
        World { state, pool, portfolio, instrument }
    }

    fn mark(w: &World, price: f64) {
        w.state.marks().set(w.instrument, price - 0.01, price + 0.01, None, "TEST", false);
    }

    async fn state_of(w: &World) -> (String, Option<String>) {
        sqlx::query_as("SELECT trading_state, state_scope FROM portfolio WHERE id = $1")
            .bind(w.portfolio)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    }

    async fn count(w: &World, sql: &str) -> i64 {
        sqlx::query_scalar(sql).bind(w.portfolio).fetch_one(&w.pool).await.unwrap()
    }

    fn today() -> NaiveDate {
        Utc::now().date_naive()
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn watcher_trips_on_a_mark_with_no_new_order() {
        let w = world(Some("USD"), 50.0, "REDUCING").await;
        mark(&w, 90.0); // 10 x -10 = -100
        let tripped = check_portfolio(&w.state, w.portfolio, today()).await.unwrap();
        assert_eq!(tripped, Some(TradingState::Reducing));
        assert_eq!(state_of(&w).await, ("REDUCING".into(), Some("limit".into())));
        assert_eq!(count(&w, "SELECT count(*) FROM risk_event WHERE portfolio_id = $1 AND action = 'limit_trip'").await, 1);
        assert_eq!(count(&w, "SELECT count(*) FROM alert WHERE portfolio_id = $1 AND kind = 'DAILY_LOSS'").await, 1);
        // A second pass changes nothing.
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), None);
        assert_eq!(count(&w, "SELECT count(*) FROM risk_event WHERE portfolio_id = $1").await, 1);
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_small_loss_does_not_trip() {
        let w = world(Some("USD"), 500.0, "REDUCING").await;
        mark(&w, 90.0);
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), None);
        assert_eq!(state_of(&w).await.0, "ACTIVE");
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn breach_action_halted_sets_halted() {
        let w = world(Some("USD"), 50.0, "HALTED").await;
        mark(&w, 90.0);
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), Some(TradingState::Halted));
        assert_eq!(state_of(&w).await.0, "HALTED");
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_trip_never_loosens_a_halted_portfolio() {
        let w = world(Some("USD"), 50.0, "REDUCING").await;
        sqlx::query("UPDATE portfolio SET trading_state = 'HALTED', state_scope = 'admin' WHERE id = $1")
            .bind(w.portfolio)
            .execute(&w.pool)
            .await
            .unwrap();
        mark(&w, 90.0);
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), None);
        assert_eq!(state_of(&w).await, ("HALTED".into(), Some("admin".into())));
        assert_eq!(count(&w, "SELECT count(*) FROM risk_event WHERE portfolio_id = $1").await, 0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_trip_keeps_the_scope_of_a_stricter_kill() {
        let w = world(Some("USD"), 50.0, "HALTED").await;
        sqlx::query("UPDATE portfolio SET trading_state = 'REDUCING', state_scope = 'admin' WHERE id = $1")
            .bind(w.portfolio)
            .execute(&w.pool)
            .await
            .unwrap();
        mark(&w, 90.0);
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), Some(TradingState::Halted));
        assert_eq!(state_of(&w).await, ("HALTED".into(), Some("admin".into())));
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn resume_waives_the_limit_until_next_utc_day() {
        let w = world(Some("USD"), 50.0, "REDUCING").await;
        mark(&w, 90.0);
        assert!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap().is_some());
        // Manual resume.
        let mut conn = w.pool.acquire().await.unwrap();
        portfolio_risk::set_state(&mut conn, w.portfolio, TradingState::Active, None).await.unwrap();
        portfolio_risk::waive_loss_today(&mut conn, w.portfolio, today()).await.unwrap();
        drop(conn);
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), None);
        assert_eq!(state_of(&w).await.0, "ACTIVE");
        let tomorrow = today() + Days::days(1);
        assert_eq!(check_portfolio(&w.state, w.portfolio, tomorrow).await.unwrap(), Some(TradingState::Reducing));
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_waiver_set_before_the_lock_stops_the_trip() {
        let w = world(Some("USD"), 50.0, "REDUCING").await;
        sqlx::query("UPDATE portfolio_limit SET loss_waived_on = $2 WHERE portfolio_id = $1")
            .bind(w.portfolio)
            .bind(today())
            .execute(&w.pool)
            .await
            .unwrap();
        assert_eq!(trip(&w.state, w.portfolio, today(), -100.0).await.unwrap(), None);
        assert_eq!(state_of(&w).await.0, "ACTIVE");
        sqlx::query("DELETE FROM portfolio_limit WHERE portfolio_id = $1").bind(w.portfolio).execute(&w.pool).await.unwrap();
        assert_eq!(trip(&w.state, w.portfolio, today() + Days::days(1), -100.0).await.unwrap(), None);
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_nan_day_pnl_trips() {
        let w = world(Some("USD"), 50.0, "REDUCING").await;
        assert_eq!(trip(&w.state, w.portfolio, today(), f64::NAN).await.unwrap(), Some(TradingState::Reducing));
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn unpriced_positions_do_not_trip() {
        let w = world(Some("USD"), 50.0, "REDUCING").await;
        // No mark, and no close for the position: no price, no Day P&L.
        sqlx::query("DELETE FROM daily_close WHERE instrument_id = $1").bind(w.instrument).execute(&w.pool).await.unwrap();
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), None);
        assert_eq!(state_of(&w).await.0, "ACTIVE");
    }

    #[tokio::test]
    #[ignore = "needs OMS_RELOAD_TEST_DATABASE_URL"]
    async fn no_base_currency_skips_the_check() {
        let w = world(None, 50.0, "REDUCING").await;
        mark(&w, 90.0);
        assert_eq!(check_portfolio(&w.state, w.portfolio, today()).await.unwrap(), None);
        assert_eq!(state_of(&w).await.0, "ACTIVE");
    }
}
