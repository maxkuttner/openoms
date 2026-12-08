//! The stored TCA result of an order. One row per order, written once.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgPool, Row};
use tracing::warn;
use uuid::Uuid;

use super::{measure, vwap};
use crate::domain::orders::state::OrderSide;

/// A fill must be this old before its order is measured, so the last minute bar is built.
pub const BAR_DELAY: Duration = Duration::minutes(3);

const NO_INSTRUMENT: &str = "instrument not found";

/// The end of the order's fills. An algo parent ends with its last child fill.
const WINDOW_END: &str = "COALESCE(CASE WHEN ao.order_id IS NOT NULL \
        THEN (SELECT max(c.last_trade_at) FROM order_state c WHERE c.parent_order_id = os.order_id AND c.contingency = 'algo') \
        ELSE os.last_trade_at END, os.last_trade_at, os.updated_at)";

#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct OrderTca {
    pub order_id: Uuid,
    pub portfolio_id: Uuid,
    pub portfolio_code: String,
    pub strategy_code: Option<String>,
    pub symbol: String,
    pub side: String,
    pub filled_qty: f64,
    pub avg_px: f64,
    /// `avg_px * filled_qty * contract size`, in the instrument currency
    pub notional: f64,
    pub currency: String,
    pub arrival_px: Option<f64>,
    pub arrival_at: Option<DateTime<Utc>>,
    pub vwap_px: Option<f64>,
    pub vwap_from: DateTime<Utc>,
    pub vwap_to: DateTime<Utc>,
    pub vwap_bars: i32,
    /// Positive means the order paid more than the benchmark
    pub slippage_arrival_bps: Option<f64>,
    pub slippage_vwap_bps: Option<f64>,
    pub arrival_reason: Option<String>,
    pub vwap_reason: Option<String>,
    pub computed_at: DateTime<Utc>,
}

/// Columns of `OrderTca`. Tables: `order_tca t`, and the joins below.
pub const SELECT_TCA: &str = "SELECT t.order_id, t.portfolio_id, p.code AS portfolio_code, s.code AS strategy_code, \
        COALESCE(i.symbol, t.instrument_id) AS symbol, t.side, t.filled_qty::float8 AS filled_qty, t.avg_px::float8 AS avg_px, \
        t.notional::float8 AS notional, t.currency, t.arrival_px::float8 AS arrival_px, t.arrival_at, t.vwap_px::float8 AS vwap_px, \
        t.vwap_from, t.vwap_to, t.vwap_bars, t.slippage_arrival_bps, t.slippage_vwap_bps, t.arrival_reason, t.vwap_reason, t.computed_at \
     FROM order_tca t JOIN portfolio p ON p.id = t.portfolio_id \
     LEFT JOIN strategy s ON s.portfolio_id = t.portfolio_id \
     LEFT JOIN instrument i ON i.id::text = t.instrument_id";

pub async fn get(pool: &PgPool, order_id: Uuid) -> Result<Option<OrderTca>, sqlx::Error> {
    sqlx::query_as(&format!("{SELECT_TCA} WHERE t.order_id = $1")).bind(order_id).fetch_optional(pool).await
}

/// Why an order without a row will never get one, or None while it may still be measured.
pub async fn unmeasured_reason(pool: &PgPool, order_id: Uuid) -> Result<Option<&'static str>, sqlx::Error> {
    let (algo_child, terminal, filled, algo_parent, fill_event): (bool, bool, bool, bool, bool) = sqlx::query_as(
        "SELECT os.contingency IS NOT DISTINCT FROM 'algo', os.status IN ('filled', 'canceled', 'expired', 'rejected'), os.cum_qty > 0, \
                EXISTS (SELECT 1 FROM algo_order ao WHERE ao.order_id = os.order_id), \
                EXISTS (SELECT 1 FROM order_event e WHERE e.order_id = os.order_id AND e.event_type IN ('order_partially_filled', 'order_filled')) \
           FROM order_state os WHERE os.order_id = $1",
    )
    .bind(order_id)
    .fetch_one(pool)
    .await?;
    Ok(if algo_child {
        Some("algo child orders are measured with their parent")
    } else if terminal && !filled {
        Some("no fills")
    } else if filled && !algo_parent && !fill_event {
        Some("no fills on the order itself")
    } else {
        None
    })
}

/// Orders ready to measure, oldest first. `only` limits the scan to those orders (tests).
pub async fn due(pool: &PgPool, now: DateTime<Utc>, limit: i64, only: Option<&[Uuid]>) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT os.order_id FROM order_state os LEFT JOIN algo_order ao ON ao.order_id = os.order_id \
         WHERE os.cum_qty > 0 AND os.avg_px IS NOT NULL \
           AND os.contingency IS DISTINCT FROM 'algo' \
           AND (os.status IN ('filled', 'canceled', 'expired') OR ao.state = 'done') \
           AND (ao.order_id IS NOT NULL OR EXISTS (SELECT 1 FROM order_event e WHERE e.order_id = os.order_id \
                AND e.event_type IN ('order_partially_filled', 'order_filled'))) \
           AND NOT EXISTS (SELECT 1 FROM order_tca t WHERE t.order_id = os.order_id) \
           AND {WINDOW_END} <= $1 \
           AND ($3::uuid[] IS NULL OR os.order_id = ANY($3)) \
         ORDER BY {WINDOW_END}, os.order_id LIMIT $2"
    ))
    .bind(now - BAR_DELAY)
    .bind(limit)
    .bind(only)
    .fetch_all(pool)
    .await
}

/// Measure one order and store the row. Returns false when a row exists or the order cannot be measured.
pub async fn compute_one(pool: &PgPool, order_id: Uuid, _now: DateTime<Utc>) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(&format!(
        "SELECT os.portfolio_id, os.instrument_id, i.id AS listing, os.side, os.cum_qty::float8 AS qty, os.avg_px::float8 AS avg_px, \
                COALESCE(os.arrival_px::float8, ao.arrival_px) AS arrival_px, COALESCE(os.arrival_at, ao.arrival_at) AS arrival_at, \
                COALESCE(os.arrival_at, ao.arrival_at, os.created_at) AS started, ao.start_at, \
                {WINDOW_END} AS ended, i.contract_size::float8 AS contract_size, i.currency \
           FROM order_state os LEFT JOIN algo_order ao ON ao.order_id = os.order_id \
           LEFT JOIN instrument i ON i.id::text = os.instrument_id \
          WHERE os.order_id = $1 AND os.cum_qty > 0 AND os.avg_px IS NOT NULL"
    ))
    .bind(order_id)
    .fetch_optional(pool)
    .await?;
    let Some(r) = row else { return Ok(false) };
    let side = if r.get::<String, _>("side").eq_ignore_ascii_case("sell") { OrderSide::Sell } else { OrderSide::Buy };
    let (qty, avg_px): (f64, f64) = (r.get("qty"), r.get("avg_px"));
    let arrival_px: Option<f64> = r.get("arrival_px");
    let ended: DateTime<Utc> = r.get("ended");
    let mut started: DateTime<Utc> = r.get("started");
    if let Some(start_at) = r.get::<Option<DateTime<Utc>>, _>("start_at") {
        started = started.max(start_at);
    }
    // An order with no instrument row is stored with a reason, so it leaves the due list.
    let listing: Option<i64> = r.get("listing");
    let market = match listing {
        Some(id) => vwap::market(pool, id, started, ended).await?,
        None => {
            warn!(%order_id, "tca: instrument not found; storing the order as not measured");
            Err(NO_INSTRUMENT.to_string())
        }
    };
    let contract_size = r.get::<Option<f64>, _>("contract_size").unwrap_or(1.0);
    let currency = r.get::<Option<String>, _>("currency").unwrap_or_else(|| "n/a".to_string());
    let vwap_px = market.as_ref().ok().map(|v| v.px);
    let bars = market.as_ref().map(|v| v.bars).unwrap_or(0);
    let mut m = measure::measure(side, avg_px, arrival_px, market.map(|v| v.px));
    if listing.is_none() {
        m.arrival_reason = Some(NO_INSTRUMENT.to_string());
        m.slippage_arrival_bps = None;
    }
    let done = sqlx::query(
        "INSERT INTO order_tca (order_id, portfolio_id, instrument_id, side, filled_qty, avg_px, notional, currency, \
                arrival_px, arrival_at, vwap_px, vwap_from, vwap_to, vwap_bars, slippage_arrival_bps, slippage_vwap_bps, \
                arrival_reason, vwap_reason) \
         VALUES ($1, $2, $3, $4, $5::float8, $6::float8, $7::float8, $8, $9::float8, $10, $11::float8, $12, $13, $14, $15, $16, $17, $18) \
         ON CONFLICT (order_id) DO NOTHING",
    )
    .bind(order_id)
    .bind(r.get::<Uuid, _>("portfolio_id"))
    .bind(r.get::<String, _>("instrument_id"))
    .bind(r.get::<String, _>("side"))
    .bind(qty)
    .bind(avg_px)
    .bind(avg_px * qty * contract_size)
    .bind(currency)
    .bind(arrival_px)
    .bind(r.get::<Option<DateTime<Utc>>, _>("arrival_at"))
    .bind(vwap_px)
    .bind(started)
    .bind(ended)
    .bind(bars as i32)
    .bind(m.slippage_arrival_bps)
    .bind(m.slippage_vwap_bps)
    .bind(m.arrival_reason)
    .bind(m.vwap_reason)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::tests::{seed_instrument, seed_order_state, seed_principal};
    use crate::strategies::test_support::dev_pool;
    use crate::tca::sweep::run_only;
    use chrono::{TimeDelta, TimeZone};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()
    }

    struct Seed {
        order: Uuid,
        inst: i64,
        /// the last fill
        last: DateTime<Utc>,
    }

    impl Seed {
        fn only(&self) -> [Uuid; 1] {
            [self.order]
        }
        fn ready(&self) -> DateTime<Utc> {
            self.last + BAR_DELAY
        }
    }

    /// A filled buy of 2 at 101 (contract size 50). Arrival 100 at t0, last fill at t0 + 5 min.
    async fn filled(pool: &PgPool, arrival: Option<f64>, bars: bool) -> Seed {
        seed(pool, arrival, bars, true).await
    }

    async fn seed(pool: &PgPool, arrival: Option<f64>, bars: bool, fill_event: bool) -> Seed {
        seed_at(pool, t0(), arrival, bars, fill_event).await
    }

    async fn seed_at(pool: &PgPool, base: DateTime<Utc>, arrival: Option<f64>, bars: bool, fill_event: bool) -> Seed {
        let (principal, _) = seed_principal(pool, "tca").await;
        let inst = seed_instrument(pool, "TCA").await;
        let order = seed_order_state(pool, principal, inst, "tca").await;
        let last = base + TimeDelta::minutes(5);
        sqlx::query("UPDATE instrument SET contract_size = 50 WHERE id = $1").bind(inst).execute(pool).await.unwrap();
        sqlx::query(
            "UPDATE order_state SET status = 'filled', cum_qty = 2, leaves_qty = 0, avg_px = 101, last_trade_at = $2, \
                    arrival_px = $3, arrival_at = CASE WHEN $3::float8 IS NULL THEN NULL ELSE $4 END, created_at = $4 WHERE order_id = $1",
        )
        .bind(order)
        .bind(last)
        .bind(arrival)
        .bind(base)
        .execute(pool)
        .await
        .unwrap();
        if fill_event {
            sqlx::query("INSERT INTO order_event (order_id, version, event_id, event_type) VALUES ($1, 1, $2, 'order_filled')")
                .bind(order)
                .bind(Uuid::new_v4())
                .execute(pool)
                .await
                .unwrap();
        }
        if bars {
            for m in 0..5 {
                sqlx::query(
                    "INSERT INTO market_bar (instrument_id, tier, open_time, open, high, low, close, volume, origin, product) \
                     VALUES ($1, '1m', $2, 100.5, 100.5, 100.5, 100.5, 10, 'built', 'TEST')",
                )
                .bind(inst)
                .bind(base + TimeDelta::minutes(m))
                .execute(pool)
                .await
                .unwrap();
            }
        }
        Seed { order, inst, last }
    }

    async fn stored(pool: &PgPool, order: Uuid) -> Option<OrderTca> {
        get(pool, order).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_filled_order_gets_one_row_with_both_slippages() {
        let pool = dev_pool().await;
        let s = filled(&pool, Some(100.0), true).await;
        assert_eq!(run_only(&pool, s.ready(), Some(&s.only())).await.unwrap(), 1);
        let r = stored(&pool, s.order).await.unwrap();
        assert!((r.slippage_arrival_bps.unwrap() - 100.0).abs() < 1e-9);
        assert!((r.slippage_vwap_bps.unwrap() - 0.5 / 100.5 * 1e4).abs() < 1e-6);
        assert_eq!((r.vwap_px, r.vwap_bars), (Some(100.5), 5));
        // price x quantity x contract size
        assert_eq!((r.notional, r.arrival_reason, r.vwap_reason), (101.0 * 2.0 * 50.0, None, None));
        assert_eq!((r.vwap_from, r.vwap_to), (t0(), s.last));
        assert_eq!(r.symbol.starts_with("WATCH"), true);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_order_without_arrival_is_stored_with_a_reason() {
        let pool = dev_pool().await;
        let s = filled(&pool, None, true).await;
        run_only(&pool, s.ready(), Some(&s.only())).await.unwrap();
        let r = stored(&pool, s.order).await.unwrap();
        assert_eq!(r.slippage_arrival_bps, None);
        assert_eq!(r.arrival_reason.as_deref(), Some("no arrival price recorded"));
        assert!(r.slippage_vwap_bps.is_some());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_order_without_bars_is_stored_with_a_vwap_reason() {
        let pool = dev_pool().await;
        let s = filled(&pool, Some(100.0), false).await;
        run_only(&pool, s.ready(), Some(&s.only())).await.unwrap();
        let r = stored(&pool, s.order).await.unwrap();
        assert_eq!((r.vwap_px, r.slippage_vwap_bps, r.vwap_bars), (None, None, 0));
        assert_eq!(r.vwap_reason.as_deref(), Some("not enough volume data"));
        assert!(r.slippage_arrival_bps.is_some());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_order_whose_last_fill_is_under_three_minutes_old_is_not_due() {
        let pool = dev_pool().await;
        let s = filled(&pool, Some(100.0), true).await;
        let early = s.last + BAR_DELAY - TimeDelta::seconds(1);
        assert_eq!(run_only(&pool, early, Some(&s.only())).await.unwrap(), 0);
        assert!(stored(&pool, s.order).await.is_none());
        assert_eq!(run_only(&pool, s.ready(), Some(&s.only())).await.unwrap(), 1);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_canceled_order_with_a_partial_fill_is_measured_and_one_with_none_is_not() {
        let pool = dev_pool().await;
        let part = filled(&pool, Some(100.0), true).await;
        sqlx::query("UPDATE order_state SET status = 'canceled', cum_qty = 1, leaves_qty = 1 WHERE order_id = $1").bind(part.order).execute(&pool).await.unwrap();
        let none = filled(&pool, Some(100.0), true).await;
        sqlx::query("UPDATE order_state SET status = 'canceled', cum_qty = 0, avg_px = NULL WHERE order_id = $1").bind(none.order).execute(&pool).await.unwrap();
        let both = [part.order, none.order];
        assert_eq!(run_only(&pool, part.ready(), Some(&both)).await.unwrap(), 1);
        assert!(stored(&pool, part.order).await.is_some());
        assert!(stored(&pool, none.order).await.is_none());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_algo_parent_is_measured_from_algo_start_and_its_children_are_not() {
        let pool = dev_pool().await;
        let s = seed(&pool, None, true, false).await;
        // The parent has no fill event and no own trade time; its child holds the last fill.
        sqlx::query("UPDATE order_state SET last_trade_at = NULL, updated_at = $2 WHERE order_id = $1").bind(s.order).bind(t0()).execute(&pool).await.unwrap();
        let start = t0() + TimeDelta::minutes(1);
        sqlx::query(
            "INSERT INTO algo_order (order_id, kind, start_at, end_at, arrival_px, arrival_at, state) VALUES ($1, 'twap', $2, $3, 100, $4, 'done')",
        )
        .bind(s.order)
        .bind(start)
        .bind(s.last)
        .bind(t0())
        .execute(&pool)
        .await
        .unwrap();
        let (principal, _) = seed_principal(&pool, "tca").await;
        let child = seed_order_state(&pool, principal, s.inst, "tca-child").await;
        sqlx::query(
            "UPDATE order_state SET parent_order_id = $2, contingency = 'algo', status = 'filled', cum_qty = 2, avg_px = 101, last_trade_at = $3 WHERE order_id = $1",
        )
        .bind(child)
        .bind(s.order)
        .bind(s.last)
        .execute(&pool)
        .await
        .unwrap();
        let both = [s.order, child];
        assert_eq!(run_only(&pool, s.ready(), Some(&both)).await.unwrap(), 1);
        let r = stored(&pool, s.order).await.unwrap();
        // the algo row price, and the window starts at the algo start
        assert_eq!(r.arrival_px, Some(100.0));
        assert_eq!((r.vwap_from, r.vwap_to), (start, s.last));
        assert!(stored(&pool, child).await.is_none());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_roll_parent_is_not_measured() {
        let pool = dev_pool().await;
        let s = seed(&pool, Some(100.0), true, false).await;
        // A roll parent has fills on its legs, not on itself: no fill event.
        assert_eq!(run_only(&pool, s.ready(), Some(&s.only())).await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn two_sweeps_store_one_row_and_the_row_is_never_updated() {
        let pool = dev_pool().await;
        let s = filled(&pool, Some(100.0), true).await;
        assert_eq!(run_only(&pool, s.ready(), Some(&s.only())).await.unwrap(), 1);
        let first = stored(&pool, s.order).await.unwrap();
        sqlx::query("UPDATE order_state SET avg_px = 150 WHERE order_id = $1").bind(s.order).execute(&pool).await.unwrap();
        assert_eq!(run_only(&pool, s.ready(), Some(&s.only())).await.unwrap(), 0);
        // a direct call does not write either
        assert!(!compute_one(&pool, s.order, s.ready()).await.unwrap());
        let again = stored(&pool, s.order).await.unwrap();
        assert_eq!((again.avg_px, again.computed_at), (101.0, first.computed_at));
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM order_tca WHERE order_id = $1").bind(s.order).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn the_row_survives_bar_pruning() {
        let pool = dev_pool().await;
        let s = filled(&pool, Some(100.0), true).await;
        run_only(&pool, s.ready(), Some(&s.only())).await.unwrap();
        sqlx::query("DELETE FROM market_bar WHERE instrument_id = $1").bind(s.inst).execute(&pool).await.unwrap();
        let r = stored(&pool, s.order).await.unwrap();
        assert_eq!((r.vwap_px, r.vwap_bars), (Some(100.5), 5));
        assert!(r.slippage_vwap_bps.is_some());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_order_with_a_missing_instrument_is_stored_with_a_reason_and_blocks_nothing() {
        let pool = dev_pool().await;
        let bad = filled(&pool, Some(100.0), false).await;
        sqlx::query("UPDATE order_state SET instrument_id = '999999999' WHERE order_id = $1").bind(bad.order).execute(&pool).await.unwrap();
        let next = filled(&pool, Some(100.0), true).await;
        let both = [bad.order, next.order];
        assert_eq!(run_only(&pool, bad.ready(), Some(&both)).await.unwrap(), 2);
        let r = stored(&pool, bad.order).await.unwrap();
        assert_eq!((r.arrival_reason.as_deref(), r.vwap_reason.as_deref()), (Some("instrument not found"), Some("instrument not found")));
        assert_eq!((r.slippage_arrival_bps, r.slippage_vwap_bps), (None, None));
        assert!(stored(&pool, next.order).await.unwrap().slippage_vwap_bps.is_some());
        assert!(due(&pool, bad.ready(), 10, Some(&both)).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn unmeasured_reason_tells_never_from_not_yet() {
        let pool = dev_pool().await;
        let working = seed(&pool, None, false, false).await;
        sqlx::query("UPDATE order_state SET status = 'working', cum_qty = 0 WHERE order_id = $1").bind(working.order).execute(&pool).await.unwrap();
        assert_eq!(unmeasured_reason(&pool, working.order).await.unwrap(), None);
        sqlx::query("UPDATE order_state SET status = 'canceled' WHERE order_id = $1").bind(working.order).execute(&pool).await.unwrap();
        assert_eq!(unmeasured_reason(&pool, working.order).await.unwrap(), Some("no fills"));
        let roll = seed(&pool, None, false, false).await;
        assert_eq!(unmeasured_reason(&pool, roll.order).await.unwrap(), Some("no fills on the order itself"));
        let plain = filled(&pool, None, false).await;
        assert_eq!(unmeasured_reason(&pool, plain.order).await.unwrap(), None);
        sqlx::query("UPDATE order_state SET contingency = 'algo' WHERE order_id = $1").bind(plain.order).execute(&pool).await.unwrap();
        assert!(unmeasured_reason(&pool, plain.order).await.unwrap().unwrap().contains("algo child"));
    }

    /// The one test that sweeps without a filter. It checks only its own rows.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_unfiltered_sweep_stores_a_due_order() {
        let pool = dev_pool().await;
        // An earlier day than the other tests, so their orders are not due at this time.
        let s = seed_at(&pool, t0() - TimeDelta::days(30), Some(100.0), true, true).await;
        crate::tca::sweep::run_once(&pool, s.ready()).await.unwrap();
        assert!(stored(&pool, s.order).await.is_some());
        assert_eq!(due(&pool, s.ready(), 1000, Some(&s.only())).await.unwrap(), Vec::<Uuid>::new());
    }
}
