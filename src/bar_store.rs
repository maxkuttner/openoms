//! Stored OHLCV bars (`market_bar`): three tiers, each with its own retention.
//! A `venue` bar replaces a `built` one for the same key, never the reverse.
//! 1d bars key on the venue's session date at 00:00 UTC.

use chrono::{DateTime, Duration, Utc};
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use gateway::md::bars::{Bar, BarOrigin, BarTier};
use sqlx::{PgPool, Row};
use tracing::warn;

const M1_RETENTION_DAYS: i64 = 30;
const H1_RETENTION_DAYS: i64 = 365;
const PRUNE_EVERY_SECS: u64 = 3600;

/// Insert or update `bars` of one tier; a built bar never overwrites a venue
/// bar. Returns the rows written. 1d `open_time` must be midnight UTC.
pub async fn upsert(pool: &PgPool, instrument_id: i64, tier: BarTier, bars: &[Bar]) -> Result<u64, sqlx::Error> {
    if tier == BarTier::D1 {
        debug_assert!(
            bars.iter().all(|b| b.open_time.time() == chrono::NaiveTime::MIN),
            "1d bars key on the session date at 00:00 UTC"
        );
    }
    if bars.is_empty() {
        return Ok(0);
    }
    // One row per key per statement (Postgres refuses to touch a row twice):
    // a venue bar beats a built one, otherwise the last one wins.
    let mut by_time: std::collections::BTreeMap<DateTime<Utc>, &Bar> = std::collections::BTreeMap::new();
    for b in bars {
        match by_time.get(&b.open_time) {
            Some(prev) if prev.origin == BarOrigin::Venue && b.origin == BarOrigin::Built => {}
            _ => {
                by_time.insert(b.open_time, b);
            }
        }
    }
    let bars: Vec<&Bar> = by_time.into_values().collect();
    let times: Vec<DateTime<Utc>> = bars.iter().map(|b| b.open_time).collect();
    let open: Vec<f64> = bars.iter().map(|b| b.open).collect();
    let high: Vec<f64> = bars.iter().map(|b| b.high).collect();
    let low: Vec<f64> = bars.iter().map(|b| b.low).collect();
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let volume: Vec<Option<f64>> = bars.iter().map(|b| b.volume).collect();
    let origin: Vec<&str> = bars.iter().map(|b| b.origin.as_str()).collect();
    let product: Vec<&str> = bars.iter().map(|b| b.product.as_str()).collect();
    let r = sqlx::query(
        "INSERT INTO market_bar (instrument_id, tier, open_time, open, high, low, close, volume, origin, product) \
         SELECT $1, $2, * FROM UNNEST($3::timestamptz[], $4::float8[], $5::float8[], $6::float8[], $7::float8[], \
                                      $8::float8[], $9::text[], $10::text[]) \
         ON CONFLICT (instrument_id, tier, open_time) DO UPDATE SET \
             open = EXCLUDED.open, high = EXCLUDED.high, low = EXCLUDED.low, close = EXCLUDED.close, \
             volume = EXCLUDED.volume, origin = EXCLUDED.origin, product = EXCLUDED.product, updated_at = now() \
         WHERE market_bar.origin = 'built' OR EXCLUDED.origin = 'venue'",
    )
    .bind(instrument_id)
    .bind(tier.as_str())
    .bind(&times)
    .bind(&open)
    .bind(&high)
    .bind(&low)
    .bind(&close)
    .bind(&volume)
    .bind(&origin)
    .bind(&product)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// Bars of one tier with `from <= open_time < to`, ascending.
pub async fn range(
    pool: &PgPool,
    instrument_id: i64,
    tier: BarTier,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<Bar>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT open_time, open, high, low, close, volume, origin, product FROM market_bar \
         WHERE instrument_id = $1 AND tier = $2 AND open_time >= $3 AND open_time < $4 ORDER BY open_time",
    )
    .bind(instrument_id)
    .bind(tier.as_str())
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            let origin: String = r.try_get("origin")?;
            Ok(Bar {
                open_time: r.try_get("open_time")?,
                open: r.try_get("open")?,
                high: r.try_get("high")?,
                low: r.try_get("low")?,
                close: r.try_get("close")?,
                volume: r.try_get("volume")?,
                origin: BarOrigin::parse(&origin)
                    .ok_or_else(|| sqlx::Error::Decode(format!("unknown bar origin {origin}").into()))?,
                product: r.try_get("product")?,
            })
        })
        .collect()
}

/// Delete `1m` bars older than 30 days and `1h` older than a year; `1d` stays.
/// Fetch records reaching into a pruned period go too, so it reads as a gap
/// again rather than as fetched and empty.
pub async fn prune(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    let (m1, h1) = (now - Duration::days(M1_RETENTION_DAYS), now - Duration::days(H1_RETENTION_DAYS));
    let r = sqlx::query(
        "DELETE FROM market_bar WHERE (tier = '1m' AND open_time < $1) OR (tier = '1h' AND open_time < $2)",
    )
    .bind(m1)
    .bind(h1)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM market_bar_fetch WHERE (tier = '1m' AND range_from < $1) OR (tier = '1h' AND range_from < $2)")
        .bind(m1)
        .bind(h1)
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "bar_prune",
    title: "Bar cleanup",
    description: "Deletes old minute and hour bars.",
    schedule: Schedule::Every(std::time::Duration::from_secs(PRUNE_EVERY_SECS)),
};

fn pass_of(result: Result<u64, String>) -> Pass {
    match result {
        Ok(0) => Pass::Idle,
        Ok(n) => Pass::done(format!("{n} bars deleted")),
        Err(e) => Pass::failed(e),
    }
}

/// Hourly prune; failures are logged, never fatal.
pub fn run_prune(pool: PgPool) {
    tokio::spawn(async move {
        registry::register(&JOB);
        loop {
            registry::run(JOB.name, || async {
                let result = prune(&pool, Utc::now()).await;
                if let Err(e) = &result {
                    warn!(error = %e, "bar prune failed");
                }
                pass_of(result.map_err(|e| e.to_string()))
            })
            .await;
            tokio::time::sleep(std::time::Duration::from_secs(PRUNE_EVERY_SECS)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn bar_prune_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok(0)), Pass::Idle);
        assert_eq!(pass_of(Ok(1200)), Pass::done("1200 bars deleted"));
        assert_eq!(pass_of(Err("db down".into())), Pass::failed("db down"));
    }

    static DB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn isolated_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("connect isolated test database")
    }

    async fn instrument(pool: &PgPool) -> i64 {
        let symbol = format!("B{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNAS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn bar(t: DateTime<Utc>, close: f64, origin: BarOrigin, product: &str) -> Bar {
        Bar { open_time: t, open: 1.0, high: 3.0, low: 0.5, close, volume: Some(10.0), origin, product: product.into() }
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn upsert_then_range_round_trips() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let mut b2 = bar(at(2026, 1, 5, 10, 1), 2.0, BarOrigin::Built, "ALPACA");
        b2.volume = None;
        let bars = vec![bar(at(2026, 1, 5, 10, 0), 1.5, BarOrigin::Venue, "IBKR_TWS"), b2];
        assert_eq!(upsert(&pool, id, BarTier::M1, &bars).await.unwrap(), 2);
        // [from, to): the end is exclusive
        let got = range(&pool, id, BarTier::M1, at(2026, 1, 5, 10, 0), at(2026, 1, 5, 10, 1)).await.unwrap();
        assert_eq!(got, vec![bars[0].clone()]);
        let got = range(&pool, id, BarTier::M1, at(2026, 1, 5, 9, 0), at(2026, 1, 5, 11, 0)).await.unwrap();
        assert_eq!(got, bars);
        assert!(range(&pool, id, BarTier::H1, at(2026, 1, 5, 9, 0), at(2026, 1, 5, 11, 0)).await.unwrap().is_empty());
        // 1d bars sit at the session date, 00:00 UTC
        let day = vec![bar(at(2026, 1, 5, 0, 0), 4.0, BarOrigin::Venue, "IBKR_TWS")];
        assert_eq!(upsert(&pool, id, BarTier::D1, &day).await.unwrap(), 1);
        assert_eq!(range(&pool, id, BarTier::D1, at(2026, 1, 1, 0, 0), at(2026, 2, 1, 0, 0)).await.unwrap(), day);
        // same key again updates in place
        let again = vec![bar(at(2026, 1, 5, 0, 0), 5.0, BarOrigin::Venue, "IBKR_TWS")];
        upsert(&pool, id, BarTier::D1, &again).await.unwrap();
        assert_eq!(range(&pool, id, BarTier::D1, at(2026, 1, 1, 0, 0), at(2026, 2, 1, 0, 0)).await.unwrap(), again);
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn venue_bar_beats_built() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let t = at(2026, 1, 5, 10, 0);
        let (lo, hi) = (t, t + Duration::minutes(1));
        // venue then built: venue kept
        upsert(&pool, id, BarTier::M1, &[bar(t, 1.0, BarOrigin::Venue, "V")]).await.unwrap();
        upsert(&pool, id, BarTier::M1, &[bar(t, 2.0, BarOrigin::Built, "B")]).await.unwrap();
        let got = range(&pool, id, BarTier::M1, lo, hi).await.unwrap();
        assert_eq!((got[0].close, got[0].origin, got[0].product.as_str()), (1.0, BarOrigin::Venue, "V"));
        // built then venue: venue wins
        let t2 = t + Duration::minutes(5);
        upsert(&pool, id, BarTier::M1, &[bar(t2, 2.0, BarOrigin::Built, "B")]).await.unwrap();
        upsert(&pool, id, BarTier::M1, &[bar(t2, 3.0, BarOrigin::Venue, "V")]).await.unwrap();
        let got = range(&pool, id, BarTier::M1, t2, t2 + Duration::minutes(1)).await.unwrap();
        assert_eq!((got[0].close, got[0].origin), (3.0, BarOrigin::Venue));
        // built over built updates
        let t3 = t + Duration::minutes(9);
        upsert(&pool, id, BarTier::M1, &[bar(t3, 1.0, BarOrigin::Built, "B")]).await.unwrap();
        upsert(&pool, id, BarTier::M1, &[bar(t3, 2.0, BarOrigin::Built, "B")]).await.unwrap();
        let got = range(&pool, id, BarTier::M1, t3, t3 + Duration::minutes(1)).await.unwrap();
        assert_eq!(got[0].close, 2.0);
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn duplicate_open_times_in_one_batch() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let t = at(2026, 1, 5, 10, 0);
        let t2 = t + Duration::minutes(1);
        let batch = [
            bar(t, 1.0, BarOrigin::Venue, "V"),
            bar(t, 2.0, BarOrigin::Built, "B"),
            bar(t2, 3.0, BarOrigin::Venue, "V"),
            bar(t2, 4.0, BarOrigin::Venue, "V2"),
        ];
        assert_eq!(upsert(&pool, id, BarTier::M1, &batch).await.unwrap(), 2);
        let got = range(&pool, id, BarTier::M1, t, t2 + Duration::minutes(1)).await.unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].close, got[0].origin), (1.0, BarOrigin::Venue));
        assert_eq!((got[1].close, got[1].product.as_str()), (4.0, "V2"));
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn prune_keeps_tiers_per_retention() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let now = at(2026, 12, 1, 12, 0);
        let day = |n: i64| now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc() - Duration::days(n);
        let b = |t| bar(t, 1.0, BarOrigin::Venue, "V");
        upsert(&pool, id, BarTier::M1, &[b(now - Duration::days(31)), b(now - Duration::days(29))]).await.unwrap();
        upsert(&pool, id, BarTier::H1, &[b(now - Duration::days(366)), b(now - Duration::days(364))]).await.unwrap();
        upsert(&pool, id, BarTier::D1, &[b(day(3000))]).await.unwrap();
        prune(&pool, now).await.unwrap();
        let far = (now - Duration::days(4000), now + Duration::days(1));
        let m1 = range(&pool, id, BarTier::M1, far.0, far.1).await.unwrap();
        assert_eq!(m1.iter().map(|x| x.open_time).collect::<Vec<_>>(), vec![now - Duration::days(29)]);
        let h1 = range(&pool, id, BarTier::H1, far.0, far.1).await.unwrap();
        assert_eq!(h1.iter().map(|x| x.open_time).collect::<Vec<_>>(), vec![now - Duration::days(364)]);
        assert_eq!(range(&pool, id, BarTier::D1, far.0, far.1).await.unwrap().len(), 1);
        // fetch records reaching into the pruned period go with it
        for (tier, days) in [("1m", 31), ("1m", 29), ("1d", 3000)] {
            sqlx::query("INSERT INTO market_bar_fetch (instrument_id, tier, range_from, range_to, product) VALUES ($1, $2, $3, $4, 'V')")
                .bind(id)
                .bind(tier)
                .bind(now - Duration::days(days))
                .bind(now - Duration::days(days) + Duration::hours(1))
                .execute(&pool)
                .await
                .unwrap();
        }
        prune(&pool, now).await.unwrap();
        let left: Vec<(String,)> = sqlx::query_as("SELECT tier FROM market_bar_fetch WHERE instrument_id = $1 ORDER BY range_from")
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, vec![("1d".to_string(),), ("1m".to_string(),)]);
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn instrument_delete_cascades() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        upsert(&pool, id, BarTier::M1, &[bar(at(2026, 1, 5, 10, 0), 1.0, BarOrigin::Venue, "V")]).await.unwrap();
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM market_bar WHERE instrument_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
}
