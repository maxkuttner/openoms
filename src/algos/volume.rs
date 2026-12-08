//! Volume inputs of the algos, read from the stored `market_bar` rows:
//! the VWAP curve, the market volume for POV, and whether a listing has volume.
//!
//! Bars are 1m (kept 30 days) and 1h. Their volume may be NULL (a quote-only
//! listing); NULL is never read as zero. Every query is by listing, tier and
//! `open_time` range: the primary key (instrument_id, tier, open_time) serves it.

use chrono::{DateTime, Duration, TimeZone, Utc};
use gateway::md::bars::{bucket_start, Bar, BarSize};
use sqlx::PgPool;

use super::schedule::{default_curve, Curve, BUCKET_SECS};
use crate::live_bars::LiveBars;
use crate::valuation::{session_close_instant, session_open_instant, trading_day};
use crate::venue_calendar::VenueCalendar;

pub const HISTORY_SESSIONS: i64 = 20;
pub const MIN_HISTORY_SESSIONS: usize = 5;
pub const BUCKET_MINUTES: i64 = 5;

/// How far back to look for the last closed minute (a stored minute may be late).
const LAST_MINUTE_LOOKBACK_MIN: i64 = 3;
/// Calendar days searched for 20 trading days.
const SEARCH_DAYS: i64 = 60;
/// A curve session needs this share of its minutes stored.
const MIN_COVERAGE_PCT: i64 = 80;
/// `has_volume` looks back this far, so a weekend or a holiday does not read as no volume.
const HAS_VOLUME_DAYS: i64 = 7;

/// The last complete sessions as (open, close), newest first. A 24/7 venue has UTC-day sessions.
fn sessions(cal: &VenueCalendar, now: DateTime<Utc>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    if cal.closed {
        return vec![];
    }
    let day0 = if cal.is_24_7() { now.date_naive() } else { now.with_timezone(&cal.tz).date_naive() + Duration::days(1) };
    let mut out = vec![];
    for k in 0..SEARCH_DAYS {
        let d = day0 - Duration::days(k);
        let span = if cal.is_24_7() {
            let open = Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap());
            Some((open, session_close_instant(Some(cal), d)))
        } else if trading_day(cal, d) {
            session_open_instant(cal, d).map(|o| (o, session_close_instant(Some(cal), d)))
        } else {
            None
        };
        if let Some((open, close)) = span.filter(|(o, c)| c > o && *c <= now) {
            out.push((open, close));
            if out.len() as i64 == HISTORY_SESSIONS {
                break;
            }
        }
    }
    out
}

/// Session length in minutes for the default curve when there is no history.
fn nominal_minutes(cal: &VenueCalendar) -> usize {
    if cal.is_24_7() {
        return 1440;
    }
    match (cal.open, cal.close) {
        (Some(o), Some(c)) => {
            let m = (c - o).num_minutes();
            (if m > 0 { m } else { m + 1440 }) as usize
        }
        _ => 390
    }
}

/// Stored 1m volume per bucket and the number of stored minutes, for each session by
/// position. Sums are exact (numeric). Venue and built rows both count: each session is
/// normalised alone, so a unit difference cancels.
async fn minute_buckets(pool: &PgPool, id: i64, sess: &[(DateTime<Utc>, DateTime<Utc>)], n: usize) -> Result<Vec<(Vec<f64>, i64)>, sqlx::Error> {
    let (opens, closes): (Vec<_>, Vec<_>) = sess.iter().copied().unzip();
    let rows: Vec<(i64, i32, f64, i64)> = sqlx::query_as(
        "SELECT s.i, floor(extract(epoch FROM b.open_time - s.o) / $4)::int4, SUM(b.volume::numeric)::float8, COUNT(*)
           FROM unnest($2::timestamptz[], $3::timestamptz[]) WITH ORDINALITY AS s(o, c, i)
           JOIN market_bar b ON b.instrument_id = $1 AND b.tier = '1m'
            AND b.open_time >= s.o AND b.open_time < s.c AND b.volume IS NOT NULL
          GROUP BY 1, 2",
    )
    .bind(id)
    .bind(&opens)
    .bind(&closes)
    .bind(BUCKET_SECS as f64)
    .fetch_all(pool)
    .await?;
    let mut out = vec![(vec![0.0; n], 0); sess.len()];
    for (i, b, v, c) in rows {
        let (vols, count) = &mut out[(i - 1) as usize];
        *count += c;
        if let Some(slot) = vols.get_mut(b as usize) {
            *slot = v;
        }
    }
    Ok(out)
}

/// Stored 1h volume for the given sessions. Each hour's volume is spread evenly over the
/// buckets it overlaps inside the session.
async fn hour_buckets(pool: &PgPool, id: i64, sess: &[(DateTime<Utc>, DateTime<Utc>)], n: usize) -> Result<Vec<Vec<f64>>, sqlx::Error> {
    let mut out = vec![];
    for (open, close) in sess {
        let rows: Vec<(DateTime<Utc>, f64)> = sqlx::query_as(
            "SELECT open_time, volume FROM market_bar
              WHERE instrument_id = $1 AND tier = '1h' AND open_time > $2 AND open_time < $3 AND volume IS NOT NULL",
        )
        .bind(id)
        .bind(*open - Duration::hours(1))
        .bind(close)
        .fetch_all(pool)
        .await?;
        let mut v = vec![0.0; n];
        for (hour, vol) in rows {
            let hour_start = hour.timestamp();
            let ks: Vec<usize> = (0..n)
                .filter(|k| {
                    let t = open.timestamp() + *k as i64 * BUCKET_SECS;
                    t >= hour_start && t < hour_start + 3600
                })
                .collect();
            for k in &ks {
                v[*k] += vol / ks.len() as f64;
            }
        }
        out.push(v);
    }
    Ok(out)
}

/// Median of each bucket's share across sessions, scaled to sum 1.
fn median_shares(shares: &[Vec<f64>], n: usize) -> Vec<f64> {
    let mut out: Vec<f64> = (0..n)
        .map(|b| {
            let mut col: Vec<f64> = shares.iter().map(|s| s[b]).collect();
            col.sort_by(|a, b| a.total_cmp(b));
            let m = col.len() / 2;
            if col.len() % 2 == 1 { col[m] } else { (col[m - 1] + col[m]) / 2.0 }
        })
        .collect();
    let sum: f64 = out.iter().sum();
    if sum > 0.0 {
        out.iter_mut().for_each(|x| *x /= sum);
    }
    out
}

/// The VWAP curve of a listing and where it came from: `"history"` (median of up to 20
/// sessions) or `"default"` (the built-in shape; the caller should log it).
pub async fn curve(pool: &PgPool, instrument_id: i64, cal: &VenueCalendar, now: DateTime<Utc>) -> Result<(Curve, &'static str), sqlx::Error> {
    let fallback = || (default_curve(nominal_minutes(cal), cal.is_24_7()), "default");
    let sess = sessions(cal, now);
    let Some((open, close)) = sess.first() else { return Ok(fallback()) };
    let n = ((*close - *open).num_minutes() / BUCKET_MINUTES).max(1) as usize;

    let minutes = minute_buckets(pool, instrument_id, &sess, n).await?;
    // a session under 80% stored minutes is partial and counts for nothing
    let mut keep: Vec<bool> = minutes.iter().map(|(_, c)| *c == 0 || *c * 100 >= (n as i64 * BUCKET_MINUTES) * MIN_COVERAGE_PCT).collect();
    let mut vols: Vec<Vec<f64>> = minutes.into_iter().map(|(v, _)| v).collect();
    // a session with no minute volume uses its hourly bars
    let missing: Vec<usize> = (0..vols.len()).filter(|i| keep[*i] && vols[*i].iter().sum::<f64>() <= 0.0).collect();
    if !missing.is_empty() {
        let part: Vec<_> = missing.iter().map(|i| sess[*i]).collect();
        for (i, v) in missing.into_iter().zip(hour_buckets(pool, instrument_id, &part, n).await?) {
            vols[i] = v;
        }
    }
    let shares: Vec<Vec<f64>> = vols
        .into_iter()
        .zip(keep.drain(..))
        .filter_map(|(v, k)| {
            let total: f64 = v.iter().sum();
            (k && total > 0.0).then(|| v.into_iter().map(|x| x / total).collect())
        })
        .collect();
    if shares.len() < MIN_HISTORY_SESSIONS {
        return Ok(fallback());
    }
    match Curve::new(median_shares(&shares, n), cal.is_24_7()) {
        Ok(c) => Ok((c, "history")),
        Err(_) => Ok(fallback()),
    }
}

/// Market volume from `since` to `now`: stored 1m volume plus the live minute when it is
/// not stored yet. `None` when nothing has a volume.
///
/// Only `built` rows count (from trades, in the units of the live bar). A `venue` row may
/// be in other units (IBKR history can be in lots of 100). The sum can drop when a partial
/// live minute rolls over; the caller keeps its previous maximum. Whole minutes only: a minute that
/// opened before `since` is left out.
pub async fn market_volume(pool: &PgPool, live: &LiveBars, instrument_id: i64, since: DateTime<Utc>, now: DateTime<Utc>) -> Result<Option<f64>, sqlx::Error> {
    volume_since(pool, live.current(instrument_id), instrument_id, since, now).await
}

async fn volume_since(pool: &PgPool, live: Option<Bar>, instrument_id: i64, since: DateTime<Utc>, now: DateTime<Utc>) -> Result<Option<f64>, sqlx::Error> {
    let (live_time, live_volume) = match &live {
        Some(b) => (Some(b.open_time), b.volume),
        None => (None, None),
    };
    let (sum, count): (Option<f64>, i64) = sqlx::query_as(
        "SELECT SUM(v)::float8, COUNT(v) FROM (
            SELECT volume::numeric AS v FROM market_bar
             WHERE instrument_id = $1 AND tier = '1m' AND origin = 'built' AND open_time >= $2 AND open_time <= $3 AND volume IS NOT NULL
            UNION ALL
            SELECT $4::float8::numeric
             WHERE $4::float8 IS NOT NULL AND $5::timestamptz >= $2 AND $5::timestamptz <= $3
               AND NOT EXISTS (SELECT 1 FROM market_bar WHERE instrument_id = $1 AND tier = '1m'
                                AND origin = 'built' AND open_time = $5::timestamptz AND volume IS NOT NULL)
         ) x",
    )
    .bind(instrument_id)
    .bind(since)
    .bind(now)
    .bind(live_volume)
    .bind(live_time)
    .fetch_one(pool)
    .await?;
    Ok(if count > 0 { sum } else { None })
}

/// Volume of the last closed minute (the newest stored built one in the last 3 minutes).
/// `None` means unknown: the caller decides what to do.
pub async fn last_minute_volume(pool: &PgPool, instrument_id: i64, now: DateTime<Utc>) -> Result<Option<f64>, sqlx::Error> {
    let end = bucket_start(BarSize::M1, now);
    sqlx::query_scalar(
        "SELECT volume FROM market_bar
          WHERE instrument_id = $1 AND tier = '1m' AND origin = 'built' AND open_time >= $2 AND open_time < $3 AND volume IS NOT NULL
          ORDER BY open_time DESC LIMIT 1",
    )
    .bind(instrument_id)
    .bind(end - Duration::minutes(LAST_MINUTE_LOOKBACK_MIN))
    .bind(end)
    .fetch_optional(pool)
    .await
}

/// Any built 1m volume in the last 7 days, or a live bar with volume.
pub async fn has_volume(pool: &PgPool, live: &LiveBars, instrument_id: i64, now: DateTime<Utc>) -> Result<bool, sqlx::Error> {
    has_volume_with(pool, live.current(instrument_id), instrument_id, now).await
}

async fn has_volume_with(pool: &PgPool, live: Option<Bar>, instrument_id: i64, now: DateTime<Utc>) -> Result<bool, sqlx::Error> {
    if live.is_some_and(|b| b.volume.is_some()) {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM market_bar
          WHERE instrument_id = $1 AND tier = '1m' AND origin = 'built' AND open_time > $2 AND open_time <= $3 AND volume IS NOT NULL)",
    )
    .bind(instrument_id)
    .bind(now - Duration::days(HAS_VOLUME_DAYS))
    .bind(now)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::test_support::dev_pool;
    use chrono::{Datelike, NaiveDate, NaiveTime};
    use gateway::md::bars::{BarOrigin, BarTier};
    use std::collections::BTreeSet;

    fn t(h: u32, m: u32) -> NaiveTime { NaiveTime::from_hms_opt(h, m, 0).unwrap() }
    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> { Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap() }
    fn nyse() -> VenueCalendar {
        VenueCalendar { tz: chrono_tz::America::New_York, open: Some(t(9, 30)), close: Some(t(16, 0)), holidays: BTreeSet::new(), closed: false }
    }
    fn crypto() -> VenueCalendar {
        VenueCalendar { tz: chrono_tz::UTC, open: None, close: None, holidays: BTreeSet::new(), closed: false }
    }

    async fn instrument(pool: &PgPool) -> i64 {
        let symbol = format!("V{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNAS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Deleting the listing deletes its bars.
    async fn drop_instrument(pool: &PgPool, id: i64) {
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(pool).await.unwrap();
    }

    fn bar(open_time: DateTime<Utc>, volume: Option<f64>) -> Bar {
        Bar { open_time, open: 1.0, high: 1.0, low: 1.0, close: 1.0, volume, origin: BarOrigin::Built, product: "TEST".into() }
    }

    async fn put(pool: &PgPool, id: i64, tier: BarTier, bars: &[Bar]) {
        crate::bar_store::upsert(pool, id, tier, bars).await.unwrap();
    }

    /// The last `n` trading days before `now`, newest first.
    fn days(cal: &VenueCalendar, now: DateTime<Utc>, n: usize) -> Vec<NaiveDate> {
        let mut d = now.date_naive();
        let mut out = vec![];
        while out.len() < n {
            d -= Duration::days(1);
            if cal.is_24_7() || trading_day(cal, d) {
                out.push(d);
            }
        }
        out
    }

    fn open_of(cal: &VenueCalendar, d: NaiveDate) -> DateTime<Utc> {
        if cal.is_24_7() { Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap()) } else { session_open_instant(cal, d).unwrap() }
    }

    fn session_close(cal: &VenueCalendar, d: NaiveDate) -> DateTime<Utc> { session_close_instant(Some(cal), d) }

    /// A full session of 1m bars: zero volume, plus the given volume at each bucket start., at the start of each 5-minute bucket.
    async fn seed(pool: &PgPool, id: i64, cal: &VenueCalendar, d: NaiveDate, buckets: &[(i64, f64)]) {
        let open = open_of(cal, d);
        let len = (session_close(cal, d) - open).num_minutes();
        let bars: Vec<Bar> = (0..len)
            .map(|m| {
                let v = buckets.iter().find(|(b, _)| b * 5 == m).map_or(0.0, |(_, v)| *v);
                bar(open + Duration::minutes(m), Some(v))
            })
            .collect();
        put(pool, id, BarTier::M1, &bars).await;
    }

    const NOW: (i32, u32, u32) = (2026, 12, 10);
    fn now() -> DateTime<Utc> { utc(NOW.0, NOW.1, NOW.2, 12, 0) }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn curve_from_history_follows_the_seeded_shape() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        for d in days(&cal, now(), 10) {
            seed(&pool, id, &cal, d, &[(0, 1000.0)]).await;
        }
        let (c, source) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(source, "history");
        assert_eq!(c.buckets.len(), 78);
        assert!(!c.wrap);
        assert!((c.buckets[0] - 1.0).abs() < 1e-9);
        assert!((c.buckets.iter().sum::<f64>() - 1.0).abs() < 1e-9);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn vwap_falls_back_to_the_default_curve() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        for d in days(&cal, now(), 4) {
            seed(&pool, id, &cal, d, &[(0, 1000.0)]).await;
        }
        let (c, source) = curve(&pool, id, &cal, now()).await.unwrap();
        // the 5th session is the first to count
        let id2 = instrument(&pool).await;
        for d in days(&cal, now(), 5) {
            seed(&pool, id2, &cal, d, &[(0, 1000.0)]).await;
        }
        let (_, source5) = curve(&pool, id2, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        drop_instrument(&pool, id2).await;
        assert_eq!(source, "default");
        assert_eq!(c, default_curve(390, false));
        assert_eq!(source5, "history");
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn curve_uses_the_median_so_one_odd_session_does_not_move_it() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        let ds = days(&cal, now(), 10);
        for d in &ds[1..] {
            seed(&pool, id, &cal, *d, &[(0, 100.0), (1, 100.0)]).await;
        }
        seed(&pool, id, &cal, ds[0], &[(5, 5000.0)]).await;
        let (c, source) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(source, "history");
        assert!((c.buckets[0] - 0.5).abs() < 1e-9 && (c.buckets[1] - 0.5).abs() < 1e-9);
        assert_eq!(c.buckets[5], 0.0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn null_volume_bars_are_ignored() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        for d in days(&cal, now(), 10) {
            put(&pool, id, BarTier::M1, &[bar(open_of(&cal, d), None)]).await;
        }
        let (c, source) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(source, "default");
        assert_eq!(c, default_curve(390, false));
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn at_most_twenty_sessions_count() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        let ds = days(&cal, now(), 25);
        // the 5 oldest sessions put volume elsewhere; they are outside the 20
        for d in &ds[..20] {
            seed(&pool, id, &cal, *d, &[(0, 10.0)]).await;
        }
        for d in &ds[20..] {
            seed(&pool, id, &cal, *d, &[(3, 10.0)]).await;
        }
        let (c, _) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert!((c.buckets[0] - 1.0).abs() < 1e-9);
        assert_eq!(c.buckets[3], 0.0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn curve_buckets_follow_the_local_open_across_dst() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        let now = utc(2026, 3, 20, 12, 0); // sessions on both sides of 8 March
        let ds = days(&cal, now, 10);
        assert!(ds.iter().any(|d| *d < NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()));
        for d in ds {
            seed(&pool, id, &cal, d, &[(0, 10.0)]).await;
        }
        let (c, source) = curve(&pool, id, &cal, now).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(source, "history");
        assert!((c.buckets[0] - 1.0).abs() < 1e-9);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn hourly_bars_fill_sessions_without_minutes() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        for d in days(&cal, now(), 6) {
            // 15:00 UTC is 10:00 New York in December: buckets 6..18
            put(&pool, id, BarTier::H1, &[bar(utc(d.year(), d.month(), d.day(), 15, 0), Some(1200.0))]).await;
        }
        let (c, source) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(source, "history");
        assert_eq!(c.buckets[0], 0.0);
        assert!((c.buckets[6] - 1.0 / 12.0).abs() < 1e-9);
        assert!((c.buckets[17] - 1.0 / 12.0).abs() < 1e-9);
        assert_eq!(c.buckets[18], 0.0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn partial_sessions_do_not_count() {
        let pool = dev_pool().await;
        let (a, b, cal) = (instrument(&pool).await, instrument(&pool).await, nyse());
        let ds = days(&cal, now(), 10);
        for (i, d) in ds.iter().enumerate() {
            // a: 6 full sessions, 4 partial ones with the volume elsewhere; b: 4 full, 6 partial
            for (id, full) in [(a, i < 6), (b, i < 4)] {
                if full {
                    seed(&pool, id, &cal, *d, &[(0, 10.0)]).await;
                } else {
                    let open = open_of(&cal, *d);
                    let bars: Vec<Bar> = (0..39).map(|m| bar(open + Duration::minutes(m), Some(if m == 15 { 10.0 } else { 0.0 }))).collect();
                    put(&pool, id, BarTier::M1, &bars).await;
                }
            }
        }
        let (ca, sa) = curve(&pool, a, &cal, now()).await.unwrap();
        let (_, sb) = curve(&pool, b, &cal, now()).await.unwrap();
        drop_instrument(&pool, a).await;
        drop_instrument(&pool, b).await;
        assert_eq!(sa, "history");
        assert_eq!(ca.buckets[3], 0.0);
        assert!((ca.buckets[0] - 1.0).abs() < 1e-9);
        assert_eq!(sb, "default");
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_hour_before_the_open_goes_to_the_buckets_inside_the_session() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, nyse());
        for d in days(&cal, now(), 6) {
            // 14:00 UTC is 09:00 New York: only 14:30 to 15:00 is in the session
            put(&pool, id, BarTier::H1, &[bar(utc(d.year(), d.month(), d.day(), 14, 0), Some(600.0))]).await;
        }
        let (c, _) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert!((c.buckets[0] - 1.0 / 6.0).abs() < 1e-9);
        assert!((c.buckets[5] - 1.0 / 6.0).abs() < 1e-9);
        assert_eq!(c.buckets[6], 0.0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_24_7_venue_uses_utc_day_sessions() {
        let pool = dev_pool().await;
        let (id, cal) = (instrument(&pool).await, crypto());
        for d in days(&cal, now(), 6) {
            seed(&pool, id, &cal, d, &[(36, 50.0)]).await; // 03:00 UTC
        }
        let (c, source) = curve(&pool, id, &cal, now()).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(source, "history");
        assert_eq!(c.buckets.len(), 288);
        assert!(c.wrap);
        assert!((c.buckets[36] - 1.0).abs() < 1e-9);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn market_volume_sums_stored_and_live_minutes() {
        let pool = dev_pool().await;
        let id = instrument(&pool).await;
        let now = utc(2026, 12, 10, 15, 3);
        let since = utc(2026, 12, 10, 15, 0);
        let mins = |m: u32| utc(2026, 12, 10, 15, m);
        put(&pool, id, BarTier::M1, &[bar(mins(0), Some(0.1)), bar(mins(1), Some(0.2)), bar(utc(2026, 12, 10, 14, 59), Some(99.0)), bar(mins(2), None)]).await;
        let stored = volume_since(&pool, None, id, since, now).await.unwrap();
        let with_live = volume_since(&pool, Some(bar(mins(3), Some(0.4))), id, since, now).await.unwrap();
        // the live minute is also stored: counted once
        put(&pool, id, BarTier::M1, &[bar(mins(3), Some(0.4))]).await;
        let both = volume_since(&pool, Some(bar(mins(3), Some(0.4))), id, since, now).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(stored, Some(0.3));
        assert_eq!(with_live, Some(0.7));
        assert_eq!(both, Some(0.7));
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn pov_ignores_venue_rows() {
        let pool = dev_pool().await;
        let id = instrument(&pool).await;
        let now = utc(2026, 12, 10, 15, 3);
        let mut venue = bar(utc(2026, 12, 10, 15, 1), Some(500.0));
        venue.origin = BarOrigin::Venue;
        put(&pool, id, BarTier::M1, &[venue.clone(), bar(utc(2026, 12, 10, 15, 2), Some(4.0))]).await;
        let sum = volume_since(&pool, None, id, utc(2026, 12, 10, 15, 0), now).await.unwrap();
        let last = last_minute_volume(&pool, id, utc(2026, 12, 10, 15, 2)).await.unwrap();
        let has = has_volume_with(&pool, None, id, utc(2026, 12, 10, 15, 2)).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(sum, Some(4.0));
        assert_eq!(last, None); // the venue minute is not used
        assert!(has);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn has_volume_looks_back_over_a_weekend() {
        let pool = dev_pool().await;
        let id = instrument(&pool).await;
        let now = utc(2026, 12, 14, 8, 0);
        put(&pool, id, BarTier::M1, &[bar(now - Duration::hours(65), Some(1.0))]).await;
        let weekend = has_volume_with(&pool, None, id, now).await.unwrap();
        let old = has_volume_with(&pool, None, id, now + Duration::days(5)).await.unwrap();
        drop_instrument(&pool, id).await;
        assert!(weekend);
        assert!(!old);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn market_volume_is_none_when_all_volume_is_null() {
        let pool = dev_pool().await;
        let id = instrument(&pool).await;
        let now = utc(2026, 12, 10, 15, 3);
        put(&pool, id, BarTier::M1, &[bar(utc(2026, 12, 10, 15, 1), None)]).await;
        let none = volume_since(&pool, Some(bar(utc(2026, 12, 10, 15, 2), None)), id, utc(2026, 12, 10, 15, 0), now).await.unwrap();
        let live_only = volume_since(&pool, Some(bar(utc(2026, 12, 10, 15, 2), Some(5.0))), id, utc(2026, 12, 10, 15, 0), now).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(none, None);
        assert_eq!(live_only, Some(5.0));
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn last_minute_volume_is_the_last_closed_minute() {
        let pool = dev_pool().await;
        let id = instrument(&pool).await;
        let now = utc(2026, 12, 10, 15, 3);
        put(&pool, id, BarTier::M1, &[bar(utc(2026, 12, 10, 15, 1), Some(7.0)), bar(utc(2026, 12, 10, 15, 2), Some(9.0)), bar(utc(2026, 12, 10, 15, 3), Some(500.0))]).await;
        let last = last_minute_volume(&pool, id, now).await.unwrap();
        let old = last_minute_volume(&pool, id, utc(2026, 12, 10, 16, 0)).await.unwrap();
        drop_instrument(&pool, id).await;
        assert_eq!(last, Some(9.0)); // the 15:03 minute is still open
        assert_eq!(old, None);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn pov_refused_without_volume() {
        let pool = dev_pool().await;
        let id = instrument(&pool).await;
        let now = utc(2026, 12, 10, 15, 3);
        put(&pool, id, BarTier::M1, &[bar(utc(2026, 12, 10, 15, 1), None)]).await;
        let before = has_volume_with(&pool, None, id, now).await.unwrap();
        let live = has_volume_with(&pool, Some(bar(utc(2026, 12, 10, 15, 3), Some(1.0))), id, now).await.unwrap();
        put(&pool, id, BarTier::M1, &[bar(utc(2026, 12, 10, 15, 2), Some(1.0))]).await;
        let after = has_volume_with(&pool, None, id, now).await.unwrap();
        let stale = has_volume_with(&pool, None, id, now + Duration::days(8)).await.unwrap();
        drop_instrument(&pool, id).await;
        assert!(!before);
        assert!(live);
        assert!(after);
        assert!(!stale);
    }
}
