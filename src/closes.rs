//! The daily close store: each venue session's official close per held
//! instrument, fetched through the venue's product order after the session
//! ends, and backfilled when an instrument is first held.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use dataprovider::InstrumentRef;
use gateway::md::closes::CloseSources;
use gateway::md::products::products;
use sqlx::PgPool;
use tracing::{debug, info, warn};

use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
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
/// The scheduler's first pass waits this long, so it never overlaps the boot backfill.
const BOOT_GRACE_SECS: u64 = 120;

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

/// What a fetch came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Fetched {
    Stored,
    /// Sources were asked and none had it (yet).
    NotAvailable,
    /// The venue has no enabled, close-capable product with a registered source:
    /// nothing to retry until the setup changes.
    NoSource,
}

/// Fetch and store `session`'s close for `inst`: first product in the venue's
/// order (enabled, able to close, with a registered source) that has one wins.
/// `Ok(false)` = nobody had it (or no source at all); `Err` only when every
/// product tried failed.
#[cfg(test)]
pub async fn fetch_close(
    pool: &PgPool,
    sources: &CloseSources,
    policy: &VenuePolicy,
    inst: &InstrumentRef,
    session: NaiveDate,
) -> Result<bool, String> {
    fetch_outcome(pool, sources, policy, inst, session).await.map(|f| f == Fetched::Stored)
}

async fn fetch_outcome(
    pool: &PgPool,
    sources: &CloseSources,
    policy: &VenuePolicy,
    inst: &InstrumentRef,
    session: NaiveDate,
) -> Result<Fetched, String> {
    let Some(venue) = inst.venue.as_deref() else { return Ok(Fetched::NoSource) };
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
                return Ok(Fetched::Stored);
            }
            Ok(Some((price, _))) => errors.push(format!("{product}: non-finite close {price}")),
            Ok(None) => {}
            Err(e) => errors.push(format!("{product}: {e}")),
        }
    }
    if tried == 0 {
        Ok(Fetched::NoSource)
    } else if errors.len() == tried {
        Err(errors.join("; "))
    } else {
        Ok(Fetched::NotAvailable)
    }
}

/// Of `ids`, those with a stored close for `session`.
async fn stored_ids(pool: &PgPool, ids: &[i64], session: NaiveDate) -> Result<HashSet<i64>, sqlx::Error> {
    let rows: Vec<i64> = sqlx::query_scalar("SELECT instrument_id FROM daily_close WHERE instrument_id = ANY($1) AND session_date = $2")
        .bind(ids)
        .bind(session)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Each instrument paired with its session, minus those already stored (one
/// query per distinct session).
async fn missing<'a>(
    pool: &PgPool,
    plan: Vec<(&'a InstrumentRef, NaiveDate)>,
) -> Result<Vec<(&'a InstrumentRef, NaiveDate)>, sqlx::Error> {
    let mut by_session: BTreeMap<NaiveDate, Vec<i64>> = BTreeMap::new();
    for (inst, session) in &plan {
        by_session.entry(*session).or_default().push(inst.id);
    }
    let mut have: HashSet<(i64, NaiveDate)> = HashSet::new();
    for (session, ids) in by_session {
        have.extend(stored_ids(pool, &ids, session).await?.into_iter().map(|id| (id, session)));
    }
    Ok(plan.into_iter().filter(|(i, s)| !have.contains(&(i.id, *s))).collect())
}

/// Per instrument and session: when a fetch that found nothing was last tried.
pub type Retries = BTreeMap<(i64, NaiveDate), DateTime<Utc>>;

/// The sessions an instrument needs stored at `now`: the latest one due (the
/// ladder's fallback) and, when it differs, the one Day P&L compares against
/// (`pricing::previous_session`: while the venue is closed, the session before
/// the last one), once it is due too. Latest first.
pub fn wanted_sessions(cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> Vec<NaiveDate> {
    let Some(latest) = closed_session(cal, now, delay_for(cal)) else { return Vec::new() };
    match crate::pricing::previous_session(cal, now) {
        // newer than `latest` = closed less than the delay ago: maybe provisional, not yet
        Some(previous) if previous < latest => vec![latest, previous],
        _ => vec![latest],
    }
}

/// One scheduler pass at `now`: for each held instrument, fetch whichever of
/// its wanted sessions (see [`wanted_sessions`]) has no stored close, retrying
/// every 10 minutes while that session is still wanted.
pub async fn tick(
    pool: &PgPool,
    sources: &CloseSources,
    policy: &VenuePolicy,
    cals: &HashMap<String, VenueCalendar>,
    held: &[InstrumentRef],
    retries: &mut Retries,
    now: DateTime<Utc>,
) -> (usize, usize) {
    let wanted: HashMap<i64, Vec<NaiveDate>> = held
        .iter()
        .map(|inst| (inst.id, wanted_sessions(inst.venue.as_deref().and_then(|v| cals.get(v)), now)))
        .collect();
    retries.retain(|(id, session), _| match wanted.get(id) {
        None => false,
        Some(sessions) if sessions.contains(session) => true,
        Some(_) => {
            warn!(instrument = *id, session = %session, "no official close found while the session was wanted; giving up");
            false
        }
    });
    let mut plan = Vec::new();
    for inst in held {
        for &session in &wanted[&inst.id] {
            if let Some(&last) = retries.get(&(inst.id, session)) {
                if now - last < Duration::minutes(RETRY_MINS) {
                    continue;
                }
            }
            plan.push((inst, session));
        }
    }
    let todo = match missing(pool, plan).await {
        Ok(t) => t,
        Err(e) => {
            warn!(error = %e, "closes: could not check the stored closes");
            return (0, 0);
        }
    };
    let mut stored = 0;
    let mut failed = 0;
    for (inst, session) in todo {
        match fetch_outcome(pool, sources, policy, inst, session).await {
            Ok(Fetched::Stored) => {
                stored += 1;
                info!(instrument = inst.id, symbol = %inst.symbol, session = %session, "stored official close");
                retries.remove(&(inst.id, session));
            }
            Ok(Fetched::NoSource) => {
                debug!(instrument = inst.id, symbol = %inst.symbol, "no close source for this venue; not retrying");
            }
            Ok(Fetched::NotAvailable) => {
                debug!(instrument = inst.id, session = %session, "official close not available yet");
                retries.insert((inst.id, session), now);
            }
            Err(e) => {
                failed += 1;
                warn!(instrument = inst.id, symbol = %inst.symbol, session = %session, error = %e, "fetching the official close failed; will retry");
                retries.insert((inst.id, session), now);
            }
        }
    }
    (stored, failed)
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "closes",
    title: "Official closes",
    description: "Fetches the official close of held instruments.",
    schedule: Schedule::Every(std::time::Duration::from_secs(TICK_SECS)),
};

/// `Ok((stored, failed))` of a tick, or the error that stopped it.
fn pass_of(result: Result<(usize, usize), String>) -> Pass {
    match result {
        Ok((0, 0)) => Pass::Idle,
        Ok((n, 0)) => Pass::done(format!("{n} closes stored")),
        Ok((n, failed)) => Pass::failed(format!("{failed} close fetches failed, {n} stored")),
        Err(e) => Pass::failed(e),
    }
}

/// The scheduler, for the life of the process.
pub async fn run(pool: PgPool, sources: CloseSources, policy: PolicyHandle) -> ! {
    registry::register(&JOB);
    let mut retries = Retries::new();
    // the boot backfill (market_data's first pass) covers the held set; don't double the requests
    tokio::time::sleep(std::time::Duration::from_secs(BOOT_GRACE_SECS)).await;
    loop {
        registry::run(JOB.name, || async {
            match (crate::market_data::held_instruments(&pool).await, load_all(&pool).await) {
                (Ok(held), Ok(cals)) => {
                    pass_of(Ok(tick(&pool, &sources, &policy.current(), &cals, &held, &mut retries, Utc::now()).await))
                }
                (Err(e), _) => {
                    warn!(error = %e, "closes: could not read held instruments");
                    pass_of(Err(e.to_string()))
                }
                (_, Err(e)) => {
                    warn!(error = %e, "closes: could not read venue calendars");
                    pass_of(Err(e.to_string()))
                }
            }
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(TICK_SECS)).await;
    }
}

/// Fetch each instrument's wanted sessions (see [`wanted_sessions`]) it lacks.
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
    let insts: Vec<InstrumentRef> = rows
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, symbol, instrument_class, asset_class, venue)| Some(InstrumentRef { id, symbol: symbol?, instrument_class, asset_class, venue }))
        .collect();
    // the same delay as the scheduler: a figure asked for right at the close may be provisional
    let plan = insts
        .iter()
        .flat_map(|inst| {
            let cal = inst.venue.as_deref().and_then(|v| cals.get(v));
            wanted_sessions(cal, now).into_iter().map(move |s| (inst, s))
        })
        .collect();
    let todo = match missing(&pool, plan).await {
        Ok(t) => t,
        Err(e) => {
            warn!(error = %e, "closes: could not check the stored closes");
            return;
        }
    };
    for (inst, session) in todo {
        match fetch_outcome(&pool, &sources, &policy, inst, session).await {
            Ok(Fetched::Stored) => info!(instrument = inst.id, symbol = %inst.symbol, session = %session, "backfilled official close"),
            Ok(_) => debug!(instrument = inst.id, session = %session, "backfill: no close available"),
            Err(e) => warn!(instrument = inst.id, session = %session, error = %e, "backfill: fetching the close failed"),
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

    #[test]
    fn closes_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok((0, 0))), Pass::Idle);
        assert_eq!(pass_of(Ok((3, 0))), Pass::Done("3 closes stored".into()));
        assert_eq!(pass_of(Ok((1, 2))), Pass::Failed("2 close fetches failed, 1 stored".into()));
        assert_eq!(pass_of(Err("db down".to_string())), Pass::Failed("db down".into()));
    }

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
    fn wanted_sessions_add_the_day_pnl_baseline_while_closed() {
        let cal = nyse();
        // Saturday: Friday (the price) and Thursday (its Day P&L baseline)
        assert_eq!(wanted_sessions(Some(&cal), utc(2026, 12, 5, 15, 0)), vec![date(2026, 12, 4), date(2026, 12, 3)]);
        // Tuesday during the session: Monday is both
        assert_eq!(wanted_sessions(Some(&cal), utc(2026, 12, 1, 16, 0)), vec![date(2026, 11, 30)]);
        // crypto just after midnight: the new day's candle is not due yet, nor asked as a baseline
        assert_eq!(wanted_sessions(None, utc(2026, 12, 2, 0, 3)), vec![date(2026, 11, 30)]);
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

    /// First held on a Saturday: Friday's close is the price, Thursday's is Day
    /// P&L's baseline, so both are fetched (XNYS's seeded calendar).
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_weekend_backfill_stores_the_last_session_and_the_one_before() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        let src = Fake::new("IBKR_TWS", vec![Ok(Some((105.0, CloseKind::OfficialClose))), Ok(Some((100.0, CloseKind::OfficialClose)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = handle(&[("XNYS", "IBKR_TWS", 1, true)]);
        let saturday = utc(2026, 12, 5, 15, 0);

        backfill(pool.clone(), sources, policy, vec![inst.id], saturday).await;

        let rows: Vec<crate::valuation::Close> = stored(&pool, inst.id)
            .await
            .into_iter()
            .map(|(session_date, price, kind, source)| crate::valuation::Close { price, session_date, kind, source })
            .collect();
        let days: Vec<NaiveDate> = rows.iter().map(|c| c.session_date).collect();
        assert_eq!(days, vec![date(2026, 12, 3), date(2026, 12, 4)]);
        // the ladder shows Friday's close with Friday-vs-Thursday Day P&L
        let closes = crate::pricing::pick_closes(&rows, Some(&nyse()), saturday);
        let p = crate::pricing::price(None, None, &closes, Some(&nyse()), None, false, None, saturday);
        let friday = rows.iter().find(|c| c.session_date == date(2026, 12, 4)).unwrap().price;
        let thursday = rows.iter().find(|c| c.session_date == date(2026, 12, 3)).unwrap().price;
        assert_eq!((p.price(), p.prev_close), (Some(friday), Some(thursday)));
        drop_inst(&pool, inst.id).await;
    }

    /// The scheduler fills a missing Day P&L baseline too, not only the latest close.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn tick_fetches_a_missing_previous_session() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        sqlx::query("INSERT INTO daily_close (instrument_id, session_date, price, kind, source) VALUES ($1, '2026-12-04', 105, 'official_close', 'IBKR_TWS')")
            .bind(inst.id).execute(&pool).await.unwrap();
        let src = Fake::new("IBKR_TWS", vec![Ok(Some((100.0, CloseKind::OfficialClose)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = VenuePolicy::from_rows(&[("XNYS", "IBKR_TWS", 1, true)]);
        let cals = HashMap::from([("XNYS".to_string(), nyse())]);
        let mut retries = Retries::new();

        let n = tick(&pool, &sources, &policy, &cals, &[inst.clone()], &mut retries, utc(2026, 12, 5, 15, 0)).await;

        assert_eq!(n, (1, 0), "one close stored");
        assert_eq!(src.calls(), 1);
        let days: Vec<NaiveDate> = stored(&pool, inst.id).await.iter().map(|r| r.0).collect();
        assert_eq!(days, vec![date(2026, 12, 3), date(2026, 12, 4)]);
        assert!(retries.is_empty());
        let again = tick(&pool, &sources, &policy, &cals, &[inst.clone()], &mut retries, utc(2026, 12, 5, 15, 0)).await;
        assert_eq!(again, (0, 0), "nothing missing, nothing stored");
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn backfill_just_after_the_close_takes_the_previous_session() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "BINANCE", "SPOT", "CRYPTO").await;
        let src = Fake::new("BINANCE", vec![Ok(Some((10.0, CloseKind::UtcClose)))]);
        let sources = CloseSources::new();
        sources.set(src.clone());
        let policy = handle(&[("BINANCE", "BINANCE", 1, true)]);

        // 00:03 UTC on the 2nd: Dec 1's candle may still be provisional
        backfill(pool.clone(), sources.clone(), policy.clone(), vec![inst.id], utc(2026, 12, 2, 0, 3)).await;
        assert_eq!(stored(&pool, inst.id).await.iter().map(|r| r.0).collect::<Vec<_>>(), vec![date(2026, 11, 30)]);
        // 00:05: now Dec 1 is due
        backfill(pool.clone(), sources, policy, vec![inst.id], utc(2026, 12, 2, 0, 5)).await;
        assert_eq!(stored(&pool, inst.id).await.len(), 2);
        drop_inst(&pool, inst.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_venue_without_a_source_is_not_retried_and_gone_instruments_are_pruned() {
        let pool = isolated_pool().await;
        let inst = seed(&pool, "XNYS", "SPOT", "EQUITY").await;
        let sources = CloseSources::new();
        let policy = VenuePolicy::from_rows(&[("XNYS", "IBKR_TWS", 1, true)]);
        let cals = HashMap::from([("XNYS".to_string(), nyse())]);
        let mut retries = Retries::new();
        retries.insert((inst.id + 1000, date(2026, 12, 1)), utc(2026, 12, 1, 21, 15));

        tick(&pool, &sources, &policy, &cals, &[inst.clone()], &mut retries, utc(2026, 12, 1, 21, 15)).await;

        assert!(retries.is_empty(), "no retry entry for no source, and the unheld one is pruned: {retries:?}");
        assert_eq!(fetch_outcome(&pool, &sources, &policy, &inst, date(2026, 12, 1)).await, Ok(Fetched::NoSource));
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
        // Tuesday's close and Monday's (Day P&L's baseline while closed) are both missing
        let sessions = |r: &Retries| r.keys().map(|k| k.1).collect::<Vec<_>>();
        assert_eq!(sessions(&retries), vec![date(2026, 11, 30), date(2026, 12, 1)]);
        // Wednesday's close is due: Monday is given up, Tuesday (now the baseline) and Wednesday are tried
        tick(&pool, &sources, &policy, &cals, &held, &mut retries, utc(2026, 12, 2, 21, 15)).await;
        assert_eq!(sessions(&retries), vec![date(2026, 12, 1), date(2026, 12, 2)]);
        assert_eq!(src.calls(), 4);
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
