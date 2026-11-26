//! The daily close store: each venue session's official close per held
//! instrument, fetched through the venue's product order after the session
//! ends, and backfilled when an instrument is first held.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use dataprovider::InstrumentRef;
use gateway::md::closes::CloseSources;
use gateway::md::products::products;
use sqlx::PgPool;
use tracing::{debug, info, warn};

use crate::mark_router::PolicyHandle;
use crate::valuation::{session_close_instant, trading_day};
use crate::venue_calendar::{load_all, VenueCalendar};
use crate::venue_sources::VenuePolicy;

/// How long after a session closes the scheduler first asks for its close.
const CLOSE_DELAY_MINS: i64 = 15;
/// Crypto sessions end at 00:00 UTC; the daily candle settles a few minutes later.
const CRYPTO_DELAY_MINS: i64 = 5;
/// How long a failed or empty fetch waits before the next try.
const RETRY_MINS: i64 = 10;
/// How often the scheduler looks at the clock.
const TICK_SECS: u64 = 60;

/// The delay after close before the scheduler first asks: crypto's UTC candle
/// needs less time to settle than an exchange's official figure.
fn delay_for(cal: Option<&VenueCalendar>) -> Duration {
    match cal {
        Some(c) if !c.is_24_7() => Duration::minutes(CLOSE_DELAY_MINS),
        _ => Duration::minutes(CRYPTO_DELAY_MINS),
    }
}

/// The latest session of the venue that closed at least `delay` ago. No
/// calendar or a 24/7 one: the UTC day that just ended. None = the calendar's
/// timezone is unreadable, so there is no telling.
pub fn closed_session(cal: Option<&VenueCalendar>, now: DateTime<Utc>, delay: Duration) -> Option<NaiveDate> {
    let Some(cal) = cal.filter(|c| !c.is_24_7()) else {
        // close at 00:00 UTC of D+1 is session D
        return Some((now - delay).date_naive() - Duration::days(1));
    };
    if cal.closed {
        return None;
    }
    let today = now.with_timezone(&cal.tz).date_naive();
    (0..=10)
        .map(|k| today - Duration::days(k))
        .find(|&d| trading_day(cal, d) && session_close_instant(Some(cal), d) + delay <= now)
}

/// Fetch and store `session`'s close for `inst`: first product in the venue's
/// order (enabled, able to close, with a registered source) that has one wins.
/// `Ok(false)` = nobody had it; `Err` only when every product tried failed.
pub async fn fetch_close(
    pool: &PgPool,
    sources: &CloseSources,
    policy: &VenuePolicy,
    inst: &InstrumentRef,
    session: NaiveDate,
) -> Result<bool, String> {
    let Some(venue) = inst.venue.as_deref() else { return Ok(false) };
    let can_close: Vec<&'static str> = products().into_iter().filter(|p| p.closes).map(|p| p.code).collect();
    let (mut tried, mut errors) = (0usize, Vec::new());
    for (product, enabled) in policy.order(venue) {
        if !enabled || !can_close.contains(&product.as_str()) {
            continue;
        }
        let Some(source) = sources.get(&product) else { continue };
        tried += 1;
        match source.close(inst, session).await {
            Ok(Some((price, kind))) if price.is_finite() => {
                sqlx::query(
                    "INSERT INTO daily_close (instrument_id, session_date, price, kind, source) \
                     VALUES ($1, $2, $3::float8::numeric, $4, $5) \
                     ON CONFLICT (instrument_id, session_date) DO UPDATE \
                     SET price = EXCLUDED.price, kind = EXCLUDED.kind, source = EXCLUDED.source, fetched_at = now()",
                )
                .bind(inst.id)
                .bind(session)
                .bind(price)
                .bind(kind.as_str())
                .bind(&product)
                .execute(pool)
                .await
                .map_err(|e| format!("storing close: {e}"))?;
                return Ok(true);
            }
            Ok(Some((price, _))) => errors.push(format!("{product}: non-finite close {price}")),
            Ok(None) => {}
            Err(e) => errors.push(format!("{product}: {e}")),
        }
    }
    if tried > 0 && errors.len() == tried {
        Err(errors.join("; "))
    } else {
        Ok(false)
    }
}

async fn has_close(pool: &PgPool, instrument_id: i64, session: NaiveDate) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM daily_close WHERE instrument_id = $1 AND session_date = $2)")
        .bind(instrument_id)
        .bind(session)
        .fetch_one(pool)
        .await
}

/// Per instrument: the session being retried and when it was last tried.
pub type Retries = BTreeMap<i64, (NaiveDate, DateTime<Utc>)>;

/// One scheduler pass at `now`: for each held instrument whose latest session
/// closed long enough ago and has no stored close, fetch it, retrying every
/// 10 minutes until the next session's close is due.
pub async fn tick(
    pool: &PgPool,
    sources: &CloseSources,
    policy: &VenuePolicy,
    cals: &HashMap<String, VenueCalendar>,
    held: &[InstrumentRef],
    retries: &mut Retries,
    now: DateTime<Utc>,
) {
    for inst in held {
        let cal = inst.venue.as_deref().and_then(|v| cals.get(v));
        let Some(session) = closed_session(cal, now, delay_for(cal)) else { continue };
        if let Some(&(was, _)) = retries.get(&inst.id) {
            if was != session {
                warn!(instrument = inst.id, symbol = %inst.symbol, session = %was, "no official close found before the next session; giving up");
                retries.remove(&inst.id);
            }
        }
        if let Some(&(_, last)) = retries.get(&inst.id) {
            if now - last < Duration::minutes(RETRY_MINS) {
                continue;
            }
        }
        match has_close(pool, inst.id, session).await {
            Ok(true) => {
                retries.remove(&inst.id);
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                warn!(error = %e, "closes: could not check the stored close");
                continue;
            }
        }
        match fetch_close(pool, sources, policy, inst, session).await {
            Ok(true) => {
                info!(instrument = inst.id, symbol = %inst.symbol, session = %session, "stored official close");
                retries.remove(&inst.id);
            }
            Ok(false) => {
                debug!(instrument = inst.id, session = %session, "official close not available yet");
                retries.insert(inst.id, (session, now));
            }
            Err(e) => {
                warn!(instrument = inst.id, symbol = %inst.symbol, session = %session, error = %e, "fetching the official close failed; will retry");
                retries.insert(inst.id, (session, now));
            }
        }
    }
}

/// The scheduler, for the life of the process.
pub async fn run(pool: PgPool, sources: CloseSources, policy: PolicyHandle) -> ! {
    let mut retries = Retries::new();
    loop {
        match (crate::market_data::held_instruments(&pool).await, load_all(&pool).await) {
            (Ok(held), Ok(cals)) => tick(&pool, &sources, &policy.current(), &cals, &held, &mut retries, Utc::now()).await,
            (Err(e), _) => warn!(error = %e, "closes: could not read held instruments"),
            (_, Err(e)) => warn!(error = %e, "closes: could not read venue calendars"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(TICK_SECS)).await;
    }
}

/// Fetch the latest closed session's close of each instrument that lacks it.
/// Called for every held instrument at boot (the first pass of `market_data`)
/// and whenever an instrument newly enters the held set.
pub async fn backfill(pool: PgPool, sources: CloseSources, policy: PolicyHandle, instrument_ids: Vec<i64>, now: DateTime<Utc>) {
    let rows: Result<Vec<(i64, Option<String>, Option<String>, Option<String>, Option<String>)>, _> = sqlx::query_as(
        "SELECT id, symbol, instrument_class, asset_class, venue FROM instrument WHERE id = ANY($1)",
    )
    .bind(&instrument_ids)
    .fetch_all(&pool)
    .await;
    let cals = match (rows.as_ref().err(), load_all(&pool).await) {
        (None, Ok(c)) => c,
        (e, c) => {
            warn!(error = ?e.map(|e| e.to_string()).or(c.err().map(|e| e.to_string())), "closes: backfill could not read instruments or calendars");
            return;
        }
    };
    let policy = policy.current();
    for (id, symbol, instrument_class, asset_class, venue) in rows.unwrap_or_default() {
        let Some(symbol) = symbol else { continue };
        let inst = InstrumentRef { id, symbol, instrument_class, asset_class, venue };
        let cal = inst.venue.as_deref().and_then(|v| cals.get(v));
        let Some(session) = closed_session(cal, now, Duration::zero()) else { continue };
        match has_close(&pool, id, session).await {
            Ok(false) => match fetch_close(&pool, &sources, &policy, &inst, session).await {
                Ok(true) => info!(instrument = id, symbol = %inst.symbol, session = %session, "backfilled official close"),
                Ok(false) => debug!(instrument = id, session = %session, "backfill: no close available"),
                Err(e) => warn!(instrument = id, session = %session, error = %e, "backfill: fetching the close failed"),
            },
            Ok(true) => {}
            Err(e) => warn!(error = %e, "closes: could not check the stored close"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::{NaiveTime, TimeZone};
    use gateway::md::closes::{CloseKind, CloseSource};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> { Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap() }
    fn date(y: i32, m: u32, d: u32) -> NaiveDate { NaiveDate::from_ymd_opt(y, m, d).unwrap() }
    fn t(h: u32, m: u32) -> NaiveTime { NaiveTime::from_hms_opt(h, m, 0).unwrap() }
    fn nyse() -> VenueCalendar {
        VenueCalendar { tz: chrono_tz::America::New_York, open: Some(t(9, 30)), close: Some(t(16, 0)), holidays: BTreeSet::new(), closed: false }
    }
    fn cme() -> VenueCalendar {
        VenueCalendar { tz: chrono_tz::America::Chicago, open: Some(t(17, 0)), close: Some(t(16, 0)), holidays: BTreeSet::new(), closed: false }
    }
    fn mins(m: i64) -> Duration { Duration::minutes(m) }

    // 2026-12-01 is a Tuesday; NY is UTC-5 in December, so 16:00 NY = 21:00 UTC.
    #[test]
    fn session_is_due_only_after_the_delay() {
        let cal = nyse();
        assert_eq!(closed_session(Some(&cal), utc(2026, 12, 1, 21, 14), mins(15)), Some(date(2026, 11, 30)));
        assert_eq!(closed_session(Some(&cal), utc(2026, 12, 1, 21, 15), mins(15)), Some(date(2026, 12, 1)));
    }

    #[test]
    fn weekend_and_holiday_sessions_do_not_exist() {
        let mut cal = nyse();
        // Sunday 2026-12-06 -> Friday's session
        assert_eq!(closed_session(Some(&cal), utc(2026, 12, 6, 12, 0), mins(15)), Some(date(2026, 12, 4)));
        cal.holidays.insert(date(2026, 12, 4));
        assert_eq!(closed_session(Some(&cal), utc(2026, 12, 6, 12, 0), mins(15)), Some(date(2026, 12, 3)));
    }

    #[test]
    fn overnight_session_is_dated_by_its_close() {
        // CME closes 16:00 Chicago (UTC-6) = 22:00 UTC; Tue 2026-12-01 session closes Tue 22:00 UTC
        assert_eq!(closed_session(Some(&cme()), utc(2026, 12, 1, 22, 15), mins(15)), Some(date(2026, 12, 1)));
        assert_eq!(closed_session(Some(&cme()), utc(2026, 12, 1, 22, 14), mins(15)), Some(date(2026, 11, 30)));
    }

    #[test]
    fn crypto_session_is_the_utc_day_that_ended() {
        assert_eq!(closed_session(None, utc(2026, 12, 2, 0, 5), mins(5)), Some(date(2026, 12, 1)));
        assert_eq!(closed_session(None, utc(2026, 12, 2, 0, 4), mins(5)), Some(date(2026, 11, 30)));
        let all_day = VenueCalendar { tz: chrono_tz::UTC, open: None, close: Some(t(0, 0)), holidays: BTreeSet::new(), closed: false };
        assert_eq!(closed_session(Some(&all_day), utc(2026, 12, 2, 0, 5), mins(5)), Some(date(2026, 12, 1)));
    }

    #[test]
    fn unreadable_calendar_has_no_session() {
        let mut cal = nyse();
        cal.closed = true;
        assert_eq!(closed_session(Some(&cal), utc(2026, 12, 2, 12, 0), mins(15)), None);
    }

    // ---- DB-backed: fetch, backfill, scheduling -------------------------------------------------

    type Answer = Result<Option<(f64, CloseKind)>, String>;

    struct Fake {
        product: &'static str,
        answers: Mutex<Vec<Answer>>,
        calls: AtomicUsize,
    }

    impl Fake {
        fn new(product: &'static str, answers: Vec<Answer>) -> Arc<Fake> {
            Arc::new(Fake { product, answers: Mutex::new(answers), calls: AtomicUsize::new(0) })
        }
        fn calls(&self) -> usize { self.calls.load(Ordering::SeqCst) }
    }

    #[async_trait]
    impl CloseSource for Fake {
        fn product(&self) -> &'static str { self.product }
        async fn close(&self, _inst: &InstrumentRef, _session: NaiveDate) -> Answer {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut a = self.answers.lock().unwrap();
            if a.len() > 1 { a.remove(0) } else { a[0].clone() }
        }
    }

    async fn isolated_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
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

    async fn seed(pool: &PgPool, venue: &str, class: &str, asset: &str) -> InstrumentRef {
        let symbol = format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, $2, $1, $3, $4, 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol).bind(venue).bind(asset).bind(class)
        .fetch_one(pool).await.unwrap();
        InstrumentRef { id, symbol, instrument_class: Some(class.into()), asset_class: Some(asset.into()), venue: Some(venue.into()) }
    }

    async fn stored(pool: &PgPool, id: i64) -> Vec<(NaiveDate, f64, String, String)> {
        sqlx::query_as("SELECT session_date, price::float8, kind, source FROM daily_close WHERE instrument_id = $1 ORDER BY session_date")
            .bind(id).fetch_all(pool).await.unwrap()
    }

    async fn drop_inst(pool: &PgPool, id: i64) {
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(pool).await.unwrap();
    }

    fn handle(rows: &[(&str, &str, i32, bool)]) -> PolicyHandle {
        let h = PolicyHandle::new();
        h.set(VenuePolicy::from_rows(rows));
        h
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn first_hold_backfills_previous_close() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "BINANCE", "SPOT", "CRYPTO").await;
        let src = Fake::new("BINANCE", vec![Ok(Some((101.5, CloseKind::UtcClose)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = handle(&[("BINANCE", "BINANCE", 1, true)]);

        backfill(pool.clone(), sources, policy, vec![inst.id], utc(2026, 12, 2, 9, 0)).await;

        assert_eq!(stored(&pool, inst.id).await, vec![(date(2026, 12, 1), 101.5, "utc_close".into(), "BINANCE".into())]);
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn closes_follow_the_venue_product_order() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        let first = Fake::new("BINANCE", vec![Ok(None)]);
        let second = Fake::new("IBKR_TWS", vec![Ok(Some((55.0, CloseKind::OfficialClose)))]);
        let sources = CloseSources::new();
        sources.set(first.clone());
        sources.set(second.clone());
        let policy = VenuePolicy::from_rows(&[("XNYS", "BINANCE", 1, true), ("XNYS", "IBKR_TWS", 2, true)]);

        let got = fetch_close(&pool, &sources, &policy, &inst, date(2026, 12, 1)).await;

        assert_eq!(got, Ok(true));
        assert_eq!((first.calls(), second.calls()), (1, 1));
        assert_eq!(stored(&pool, inst.id).await, vec![(date(2026, 12, 1), 55.0, "official_close".into(), "IBKR_TWS".into())]);
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn disabled_and_unregistered_products_are_skipped_and_all_errors_is_err() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        let off = Fake::new("BINANCE", vec![Ok(Some((1.0, CloseKind::OfficialClose)))]);
        let bad = Fake::new("IBKR_TWS", vec![Err("down".into())]);
        let sources = CloseSources::new();
        sources.set(off.clone());
        sources.set(bad.clone());
        let policy = VenuePolicy::from_rows(&[
            ("XNYS", "BINANCE", 1, false),
            ("XNYS", "OKX", 2, true), // no source registered
            ("XNYS", "IBKR_TWS", 3, true),
            ("XNYS", "DATABENTO", 4, true), // cannot close
        ]);

        let got = fetch_close(&pool, &sources, &policy, &inst, date(2026, 12, 1)).await;

        assert!(got.is_err(), "{got:?}");
        assert_eq!((off.calls(), bad.calls()), (0, 1));
        assert!(stored(&pool, inst.id).await.is_empty());
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_existing_close_is_not_refetched() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "BINANCE", "SPOT", "CRYPTO").await;
        sqlx::query("INSERT INTO daily_close (instrument_id, session_date, price, kind, source) VALUES ($1, '2026-12-01', 99, 'utc_close', 'BINANCE')")
            .bind(inst.id).execute(&pool).await.unwrap();
        let src = Fake::new("BINANCE", vec![Ok(Some((1.0, CloseKind::UtcClose)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = handle(&[("BINANCE", "BINANCE", 1, true)]);

        backfill(pool.clone(), sources, policy, vec![inst.id], utc(2026, 12, 2, 9, 0)).await;

        assert_eq!(src.calls(), 0);
        assert_eq!(stored(&pool, inst.id).await[0].1, 99.0);
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn failed_fetch_is_retried_later() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        let src = Fake::new("IBKR_TWS", vec![Err("boom".into()), Ok(None), Ok(Some((70.0, CloseKind::OfficialClose)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = VenuePolicy::from_rows(&[("XNYS", "IBKR_TWS", 1, true)]);
        let cals = HashMap::from([("XNYS".to_string(), nyse())]);
        let held = [inst.clone()];
        let mut retries = Retries::new();
        let tue_close = utc(2026, 12, 1, 21, 0);
        sqlx::query("INSERT INTO daily_close (instrument_id, session_date, price, kind, source) VALUES ($1, '2026-11-30', 60, 'official_close', 'IBKR_TWS')")
            .bind(inst.id).execute(&pool).await.unwrap();

        tick(&pool, &sources, &policy, &cals, &held, &mut retries, tue_close + mins(14)).await;
        assert_eq!(src.calls(), 0, "not due before close + 15 min");
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, tue_close + mins(15)).await;
        assert_eq!(src.calls(), 1);
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, tue_close + mins(20)).await;
        assert_eq!(src.calls(), 1, "no retry before 10 min");
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, tue_close + mins(25)).await;
        assert_eq!(src.calls(), 2);
        assert_eq!(stored(&pool, inst.id).await.len(), 1, "only Monday's");
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, tue_close + mins(35)).await;
        assert_eq!(src.calls(), 3);
        assert_eq!(stored(&pool, inst.id).await.len(), 2);
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, tue_close + mins(60)).await;
        assert_eq!(src.calls(), 3, "stored: done");
        assert!(retries.is_empty());
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn retries_stop_when_the_next_session_is_due() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        let src = Fake::new("IBKR_TWS", vec![Ok(None)]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = VenuePolicy::from_rows(&[("XNYS", "IBKR_TWS", 1, true)]);
        let cals = HashMap::from([("XNYS".to_string(), nyse())]);
        let held = [inst.clone()];
        let mut retries = Retries::new();

        tick(&pool, &sources, &policy, &cals, &held, &mut retries, utc(2026, 12, 1, 21, 15)).await;
        assert_eq!(retries.get(&inst.id).map(|r| r.0), Some(date(2026, 12, 1)));
        // Wednesday's close is due: Tuesday is given up, Wednesday is tried
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, utc(2026, 12, 2, 21, 15)).await;
        assert_eq!(retries.get(&inst.id).map(|r| r.0), Some(date(2026, 12, 2)));
        assert_eq!(src.calls(), 2);
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn settlement_kind_is_stored_for_futures() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XCME", "FUTURE", "INDEX").await;
        let kind = CloseKind::for_instrument(&inst);
        assert_eq!(kind, CloseKind::Settlement);
        let src = Fake::new("IBKR_TWS", vec![Ok(Some((6000.25, kind)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = handle(&[("XCME", "IBKR_TWS", 1, true)]);

        // Tue 2026-12-01 09:00 UTC: CME's Monday session (closed Mon 22:00 UTC) is the latest
        backfill(pool.clone(), sources, policy, vec![inst.id], utc(2026, 12, 1, 9, 0)).await;

        assert_eq!(stored(&pool, inst.id).await, vec![(date(2026, 11, 30), 6000.25, "settlement".into(), "IBKR_TWS".into())]);
        drop_inst(&pool, inst.id).await;
    }

    #[test]
    fn default_kinds() {
        let r = |c: &str, a: &str| InstrumentRef { id: 1, symbol: "X".into(), instrument_class: Some(c.into()), asset_class: Some(a.into()), venue: None };
        assert_eq!(CloseKind::for_instrument(&r("FUTURE", "INDEX")), CloseKind::Settlement);
        assert_eq!(CloseKind::for_instrument(&r("SPOT", "CRYPTO")), CloseKind::UtcClose);
        assert_eq!(CloseKind::for_instrument(&r("SPOT", "EQUITY")), CloseKind::OfficialClose);
        assert_eq!(CloseKind::for_instrument(&r("OPTION", "EQUITY")), CloseKind::OfficialClose);
    }
}
