//! Interval VWAP of the stored 1-minute `built` bars.
//!
//! Only `built` rows count: a `venue` volume may be in other units (IBKR lots).
//! A minute with a NULL volume is skipped, never read as zero.

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use sqlx::PgPool;

use super::measure::VWAP_MIN_COVERAGE_PCT;

const NOT_ENOUGH: &str = "not enough volume data";

#[derive(Debug, Clone, PartialEq)]
pub struct Vwap {
    pub px: f64,
    pub bars: i64,
    pub minutes: i64,
}

/// VWAP of (high, low, close, volume) bars over a window of `minutes`.
/// The price of a bar is (high + low + close) / 3. A bar with a bad price or no volume is skipped and does not count as covered.
pub fn compute(bars: &[(f64, f64, f64, f64)], minutes: i64) -> Result<Vwap, String> {
    let (mut value, mut volume, mut used) = (0.0, 0.0, 0i64);
    for &(h, l, c, v) in bars {
        let typical = (h + l + c) / 3.0;
        if !typical.is_finite() || typical <= 0.0 || !v.is_finite() || v <= 0.0 {
            continue;
        }
        value += typical * v;
        volume += v;
        used += 1;
    }
    let px = value / volume;
    if minutes <= 0 || used * 100 < minutes * VWAP_MIN_COVERAGE_PCT || volume <= 0.0 || !px.is_finite() {
        return Err(NOT_ENOUGH.to_string());
    }
    Ok(Vwap { px, bars: used, minutes })
}

fn floor_minute(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(TimeDelta::minutes(1)).unwrap_or(t)
}

/// (start, end, minutes): the first whole minute at or after `from`, the minute of `to`
/// (excluded) and the count. An order inside one minute uses the minute that holds `from`.
pub fn window(from: DateTime<Utc>, to: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>, i64) {
    let down = floor_minute(from);
    let start = if down == from { from } else { down + TimeDelta::minutes(1) };
    let end = floor_minute(to);
    let minutes = (end - start).num_minutes();
    if minutes > 0 {
        (start, end, minutes)
    } else {
        (down, down + TimeDelta::minutes(1), 1)
    }
}

/// The VWAP of a listing over `from..to`, or the reason there is none.
pub async fn market(pool: &PgPool, instrument_id: i64, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Result<Vwap, String>, sqlx::Error> {
    let (start, end, minutes) = window(from, to);
    let bars: Vec<(f64, f64, f64, f64)> = sqlx::query_as(
        "SELECT high, low, close, volume FROM market_bar
          WHERE instrument_id = $1 AND tier = '1m' AND origin = 'built' AND volume IS NOT NULL
            AND open_time >= $2 AND open_time < $3",
    )
    .bind(instrument_id)
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .await?;
    Ok(compute(&bars, minutes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, h, m, s).unwrap()
    }

    #[test]
    fn vwap_is_volume_weighted_typical_price() {
        // typical 100 with volume 1, typical 200 with volume 3 -> 175
        let v = compute(&[(100.0, 90.0, 110.0, 1.0), (210.0, 190.0, 200.0, 3.0)], 2).unwrap();
        assert!((v.px - 175.0).abs() < 1e-9);
        assert_eq!((v.bars, v.minutes), (2, 2));
    }

    #[test]
    fn vwap_needs_80_percent_coverage() {
        let bar = (10.0, 10.0, 10.0, 1.0);
        assert_eq!(compute(&[bar; 7], 10), Err("not enough volume data".into()));
        assert!(compute(&[bar; 8], 10).is_ok());
    }

    #[test]
    fn zero_volume_or_bad_bars_give_no_vwap() {
        assert!(compute(&[(1.0, 1.0, 1.0, 0.0)], 1).is_err());
        assert!(compute(&[], 1).is_err());
        assert!(compute(&[(1.0, 1.0, 1.0, 1.0)], 0).is_err());
        assert!(compute(&[(f64::NAN, 1.0, 1.0, 1.0)], 1).is_err());
        assert!(compute(&[(1.0, 1.0, 1.0, f64::INFINITY)], 1).is_err());
        assert!(compute(&[(1.0, 1.0, 1.0, -1.0)], 1).is_err());
        // a bad bar is skipped, the rest still count
        assert!(compute(&[(f64::NAN, 1.0, 1.0, 1.0), (2.0, 2.0, 2.0, 1.0)], 1).is_ok());
    }

    #[test]
    fn zero_price_and_zero_volume_bars_are_not_covered() {
        // 2 of 2 minutes would pass; the zero bars must not count
        assert!(compute(&[(2.0, 2.0, 2.0, 1.0), (0.0, 0.0, 0.0, 5.0)], 2).is_err());
        assert!(compute(&[(2.0, 2.0, 2.0, 1.0), (3.0, 3.0, 3.0, 0.0)], 2).is_err());
        let v = compute(&[(2.0, 2.0, 2.0, 1.0), (0.0, 0.0, 0.0, 5.0)], 1).unwrap();
        assert_eq!((v.px, v.bars), (2.0, 1));
    }

    #[test]
    fn window_widens_to_the_minute_of_a_short_order() {
        assert_eq!(window(at(10, 0, 5), at(10, 0, 40)), (at(10, 0, 0), at(10, 1, 0), 1));
        assert_eq!(window(at(10, 0, 0), at(10, 0, 40)), (at(10, 0, 0), at(10, 1, 0), 1));
        assert_eq!(window(at(10, 0, 50), at(10, 1, 10)), (at(10, 0, 0), at(10, 1, 0), 1));
        // a window that ends before it starts
        assert_eq!(window(at(10, 0, 30), at(10, 0, 10)), (at(10, 0, 0), at(10, 1, 0), 1));
    }

    #[test]
    fn window_ignores_the_partial_first_and_last_minute() {
        assert_eq!(window(at(10, 0, 30), at(10, 5, 30)), (at(10, 1, 0), at(10, 5, 0), 4));
        assert_eq!(window(at(10, 0, 0), at(10, 5, 0)), (at(10, 0, 0), at(10, 5, 0), 5));
    }

    async fn instrument(pool: &PgPool) -> i64 {
        let symbol = format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNAS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed(pool: &PgPool, id: i64, t: DateTime<Utc>, px: f64, volume: Option<f64>, origin: &str) {
        sqlx::query(
            "INSERT INTO market_bar (instrument_id, tier, open_time, open, high, low, close, volume, origin, product) \
             VALUES ($1, '1m', $2, $3, $3, $3, $3, $4, $5, 'TEST')",
        )
        .bind(id)
        .bind(t)
        .bind(px)
        .bind(volume)
        .bind(origin)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn vwap_skips_null_volume_and_uses_built_bars_only() {
        let pool = crate::strategies::test_support::dev_pool().await;
        let id = instrument(&pool).await;
        let base = at(10, 0, 0);
        // 5-minute window; four built bars (10, 20, 10, 20 at volume 1) = 80%
        for (i, px) in [(0, 10.0), (1, 20.0), (2, 10.0), (3, 20.0)] {
            seed(&pool, id, base + TimeDelta::minutes(i), px, Some(1.0), "built").await;
        }
        // not counted: a venue bar, a NULL-volume bar, a bar at the end instant
        seed(&pool, id, base + TimeDelta::minutes(4), 1000.0, Some(1000.0), "venue").await;
        let found = market(&pool, id, base, base + TimeDelta::minutes(5)).await.unwrap();
        seed(&pool, id, base + TimeDelta::minutes(5), 1000.0, Some(1000.0), "built").await;
        let with_end = market(&pool, id, base, base + TimeDelta::minutes(5)).await.unwrap();
        sqlx::query("DELETE FROM market_bar WHERE instrument_id = $1 AND open_time = $2")
            .bind(id)
            .bind(base + TimeDelta::minutes(4))
            .execute(&pool)
            .await
            .unwrap();
        seed(&pool, id, base + TimeDelta::minutes(4), 1000.0, None, "built").await;
        let with_null = market(&pool, id, base, base + TimeDelta::minutes(5)).await.unwrap();
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
        let v = found.unwrap();
        assert!((v.px - 15.0).abs() < 1e-9);
        assert_eq!((v.bars, v.minutes), (4, 5));
        assert_eq!(with_end, Ok(v.clone()));
        assert_eq!(with_null, Ok(v));
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn vwap_of_an_unknown_listing_is_not_enough_data() {
        let pool = crate::strategies::test_support::dev_pool().await;
        let r = market(&pool, i64::MAX, at(10, 0, 0), at(10, 5, 0)).await.unwrap();
        assert_eq!(r, Err("not enough volume data".into()));
    }
}
