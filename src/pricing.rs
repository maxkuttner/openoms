//! Request-time pricing of held listings: the valuation ladder (`valuation.rs`)
//! fed with the live mark, the stored closes and the venue calendar, plus the
//! previous session's close Day P&L compares against. The DB read is here;
//! the choice of which close is which is pure.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use sqlx::PgPool;

use crate::closes::closed_session;
use crate::marks::Mark;
use crate::valuation::{resolve, trading_day, venue_open, Close, Step, Valuation};
use crate::venue_calendar::{load_all, VenueCalendar};
use crate::venue_sources::VenuePolicy;

/// How long a loaded set of venue calendars is used before it is read again.
const CALENDAR_TTL: StdDuration = StdDuration::from_secs(600);
/// Stored closes read per instrument: enough for the latest close and the
/// previous session's across a long holiday stretch.
const CLOSES_PER_INSTRUMENT: i64 = 10;

/// The closes one instrument's pricing needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InstrumentCloses {
    /// The latest close of a session that has ended: the ladder's fallback.
    pub latest: Option<Close>,
    /// The close of the session before the current one: Day P&L's baseline.
    pub previous: Option<Close>,
}

/// One instrument, priced.
#[derive(Clone, Debug, PartialEq)]
pub struct Priced {
    pub valuation: Valuation,
    pub prev_close: Option<f64>,
}

impl Priced {
    pub fn price(&self) -> Option<f64> {
        match &self.valuation {
            Valuation::Priced { price, .. } => Some(*price),
            Valuation::NoPrice { .. } => None,
        }
    }
}

pub fn step_str(step: Step) -> &'static str {
    match step {
        Step::Mid => "mid",
        Step::Last => "last",
        Step::Close => "close",
    }
}

/// The session Day P&L compares against: the last session that closed before
/// the current one started. While the venue is closed the current session is
/// the last closed one, so on a Saturday it is Thursday's (Friday's day P&L).
/// None = the calendar is unreadable.
pub fn previous_session(cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> Option<NaiveDate> {
    let last_closed = closed_session(cal, now, Duration::zero())?;
    if venue_open(cal, now) {
        return Some(last_closed);
    }
    // closed: the current session is the last closed one; take the one before it
    match cal.filter(|c| !c.is_24_7()) {
        None => Some(last_closed - Duration::days(1)),
        Some(cal) => (1..=10).map(|k| last_closed - Duration::days(k)).find(|&d| trading_day(cal, d)),
    }
}

/// Of an instrument's stored closes (any order), the ladder's fallback and
/// Day P&L's baseline at `now`.
pub fn pick_closes(rows: &[Close], cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> InstrumentCloses {
    let last_closed = closed_session(cal, now, Duration::zero());
    let previous = previous_session(cal, now);
    InstrumentCloses {
        latest: last_closed
            .and_then(|last| rows.iter().filter(|c| c.session_date <= last).max_by_key(|c| c.session_date))
            .cloned(),
        // exactly that session: an older close would stretch "day" over several sessions
        previous: previous.and_then(|p| rows.iter().find(|c| c.session_date == p)).cloned(),
    }
}

/// Whether the venue has at least one product that could price it.
pub fn has_source(policy: &VenuePolicy, venue: Option<&str>) -> bool {
    let Some(venue) = venue else { return false };
    policy.order(venue).iter().any(|(product, _)| policy.rank(venue, product).is_some())
}

/// Price one instrument. `unsubscribed` is why its IBKR line is missing, if it
/// is (`ibkr_tws::feed::unsubscribed_reason`); it names a no-price.
pub fn price(
    mark: Option<&Mark>,
    closes: &InstrumentCloses,
    cal: Option<&VenueCalendar>,
    has_source: bool,
    unsubscribed: Option<String>,
    now: DateTime<Utc>,
) -> Priced {
    let valuation = match resolve(mark, closes.latest.as_ref(), cal, has_source, now) {
        Valuation::NoPrice { reason } => Valuation::NoPrice { reason: unsubscribed.unwrap_or(reason) },
        priced => priced,
    };
    let prev_close = closes.previous.as_ref().filter(|prev| match &valuation {
        // valued at a close no newer than the baseline (today's close not stored
        // yet): price minus baseline is not a day's change, so no baseline at all
        Valuation::Priced { step: Step::Close, close_date: Some(d), .. } => *d > prev.session_date,
        _ => true,
    });
    let prev_close = prev_close.map(|c| c.price).filter(|p| p.is_finite() && *p != 0.0);
    Priced { valuation, prev_close }
}

/// The stored closes of `ids`, newest first, a bounded number each (one query).
pub async fn load_closes(pool: &PgPool, ids: &[i64]) -> Result<HashMap<i64, Vec<Close>>, sqlx::Error> {
    let rows: Vec<(i64, NaiveDate, f64, String, String)> = sqlx::query_as(
        "SELECT d.instrument_id, d.session_date, d.price::float8, d.kind, d.source \
           FROM unnest($1::bigint[]) AS i(id) \
           CROSS JOIN LATERAL ( \
               SELECT instrument_id, session_date, price, kind, source FROM daily_close c \
                WHERE c.instrument_id = i.id ORDER BY session_date DESC LIMIT $2) d",
    )
    .bind(ids)
    .bind(CLOSES_PER_INSTRUMENT)
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<i64, Vec<Close>> = HashMap::new();
    for (id, session_date, price, kind, source) in rows {
        out.entry(id).or_default().push(Close { price, session_date, kind, source });
    }
    Ok(out)
}

/// Price each `(instrument id, venue)` at `now` from the app's marks, stored
/// closes, calendars and source policy.
pub async fn price_all(
    state: &crate::app_state::AppState,
    instruments: &[(i64, Option<String>)],
    now: DateTime<Utc>,
) -> Result<HashMap<i64, Priced>, PricingError> {
    let ids: Vec<i64> = instruments.iter().map(|(id, _)| *id).collect();
    let cals = state.calendars().get(state.pool()).await?;
    let stored = load_closes(state.pool(), &ids).await?;
    let policy = state.venue_policy().current();
    let marks = state.marks();
    Ok(instruments
        .iter()
        .map(|(id, venue)| {
            let cal = venue.as_deref().and_then(|v| cals.get(v));
            let closes = pick_closes(stored.get(id).map(Vec::as_slice).unwrap_or(&[]), cal, now);
            let priced = price(
                marks.get_any(*id).as_ref(),
                &closes,
                cal,
                has_source(&policy, venue.as_deref()),
                gateway::connectors::ibkr_tws::feed::unsubscribed_reason(*id),
                now,
            );
            (*id, priced)
        })
        .collect())
}

/// Why request-time pricing failed.
#[derive(Debug)]
pub enum PricingError {
    /// No venue calendars have ever loaded: without them every venue would read as open 24/7.
    CalendarsUnavailable(sqlx::Error),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for PricingError {
    fn from(e: sqlx::Error) -> Self { PricingError::Db(e) }
}

/// The venue calendars, read from the DB at most every 10 minutes.
#[derive(Clone, Default)]
pub struct CalendarCache {
    slot: Arc<tokio::sync::Mutex<Option<(Instant, Arc<HashMap<String, VenueCalendar>>)>>>,
    /// Set by `invalidate`: the next `get` reloads whatever the TTL says.
    dirty: Arc<std::sync::atomic::AtomicBool>,
}

impl CalendarCache {
    /// The cached calendars, reloaded when older than the TTL. A failed reload
    /// keeps serving the previous set; with none, the error is returned (an
    /// empty set would read every venue as open 24/7).
    pub async fn get(&self, pool: &PgPool) -> Result<Arc<HashMap<String, VenueCalendar>>, PricingError> {
        let mut slot = self.slot.lock().await;
        let dirty = self.dirty.swap(false, std::sync::atomic::Ordering::SeqCst);
        if let Some((at, cals)) = slot.as_ref() {
            if !dirty && at.elapsed() < CALENDAR_TTL {
                return Ok(cals.clone());
            }
        }
        match load_all(pool).await {
            Ok(cals) => {
                let cals = Arc::new(cals);
                *slot = Some((Instant::now(), cals.clone()));
                Ok(cals)
            }
            Err(e) => match slot.as_ref() {
                Some((_, stale)) => {
                    tracing::warn!(error = %e, "venue calendars: reload failed; using the previous set");
                    Ok(stale.clone())
                }
                None => Err(PricingError::CalendarsUnavailable(e)),
            },
        }
    }

    /// Make the next `get` reload (after an admin edits a calendar). Until a
    /// reload succeeds the previous set is still served.
    // no admin calendar editor calls this yet
    #[allow(dead_code)]
    pub fn invalidate(&self) {
        self.dirty.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn set_for_test(&self, cals: HashMap<String, VenueCalendar>) {
        *self.slot.try_lock().unwrap() = Some((Instant::now(), Arc::new(cals)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveTime, TimeZone};
    use std::collections::BTreeSet;

    fn t(h: u32, m: u32) -> NaiveTime { NaiveTime::from_hms_opt(h, m, 0).unwrap() }
    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> { Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap() }
    fn date(y: i32, m: u32, d: u32) -> NaiveDate { NaiveDate::from_ymd_opt(y, m, d).unwrap() }
    fn nyse() -> VenueCalendar {
        VenueCalendar { tz: chrono_tz::America::New_York, open: Some(t(9, 30)), close: Some(t(16, 0)), holidays: BTreeSet::new(), closed: false }
    }
    fn cme() -> VenueCalendar {
        VenueCalendar { tz: chrono_tz::America::Chicago, open: Some(t(17, 0)), close: Some(t(16, 0)), holidays: BTreeSet::new(), closed: false }
    }
    fn close(day: NaiveDate, price: f64) -> Close {
        Close { price, session_date: day, kind: "official_close".into(), source: "DATABENTO".into() }
    }
    fn quote(bid: f64, ask: f64, ts: DateTime<Utc>) -> Mark {
        Mark { bid, ask, last: None, ts, source: "IBKR_TWS", delayed: true }
    }
    // 2026-12-01 Tue; 2026-12-04 Fri; 2026-12-05 Sat. NY = UTC-5.
    fn tue_open() -> DateTime<Utc> { utc(2026, 12, 1, 16, 0) }
    fn saturday() -> DateTime<Utc> { utc(2026, 12, 5, 15, 0) }

    #[test]
    fn previous_session_while_open_is_the_last_closed_one() {
        assert_eq!(previous_session(Some(&nyse()), tue_open()), Some(date(2026, 11, 30)));
        // before Tuesday's open the current session is Monday's (closed): previous = Friday
        assert_eq!(previous_session(Some(&nyse()), utc(2026, 12, 1, 13, 0)), Some(date(2026, 11, 27)));
    }

    #[test]
    fn previous_session_skips_holidays() {
        let mut cal = nyse();
        cal.holidays.insert(date(2026, 12, 3));
        // Saturday: current = Friday, previous = Wednesday (Thursday a holiday)
        assert_eq!(previous_session(Some(&cal), saturday()), Some(date(2026, 12, 2)));
    }

    #[test]
    fn previous_session_overnight_and_crypto() {
        // CME Sunday 18:00 Chicago (Mon 00:00 UTC): Monday's session is open, previous = Friday
        assert_eq!(previous_session(Some(&cme()), utc(2026, 11, 30, 0, 0)), Some(date(2026, 11, 27)));
        // crypto: the UTC day before today
        assert_eq!(previous_session(None, utc(2026, 12, 2, 0, 5)), Some(date(2026, 12, 1)));
        let mut bad = nyse();
        bad.closed = true;
        assert_eq!(previous_session(Some(&bad), saturday()), None);
    }

    #[test]
    fn day_pnl_uses_previous_session_close() {
        let rows = [close(date(2026, 11, 30), 100.0), close(date(2026, 11, 27), 90.0)];
        let closes = pick_closes(&rows, Some(&nyse()), tue_open());
        assert_eq!(closes.previous.as_ref().map(|c| c.price), Some(100.0));
        let m = quote(109.0, 111.0, tue_open() - Duration::seconds(5));
        let p = price(Some(&m), &closes, Some(&nyse()), true, None, tue_open());
        assert_eq!((p.price(), p.prev_close), (Some(110.0), Some(100.0)));
    }

    #[test]
    fn day_pnl_on_saturday_is_fridays() {
        let rows = [close(date(2026, 12, 3), 100.0), close(date(2026, 12, 4), 105.0), close(date(2026, 12, 2), 1.0)];
        let closes = pick_closes(&rows, Some(&nyse()), saturday());
        let p = price(None, &closes, Some(&nyse()), true, None, saturday());
        // Friday's close vs Thursday's
        assert_eq!((p.price(), p.prev_close), (Some(105.0), Some(100.0)));
    }

    #[test]
    fn no_previous_close_stored_means_no_day_pnl_baseline() {
        // Monday's close missing: never fall back to an older session
        let rows = [close(date(2026, 11, 27), 90.0)];
        let closes = pick_closes(&rows, Some(&nyse()), tue_open());
        assert_eq!(closes.previous, None);
        assert_eq!(closes.latest.map(|c| c.price), Some(90.0));
    }

    #[test]
    fn a_missing_current_close_is_no_day_pnl_baseline_not_zero() {
        // Tue 16:05 NY: Tuesday's session has closed but its close is not stored yet
        let now = utc(2026, 12, 1, 21, 5);
        let rows = [close(date(2026, 11, 30), 100.0)];
        let closes = pick_closes(&rows, Some(&nyse()), now);
        let p = price(None, &closes, Some(&nyse()), true, None, now);
        // the price still falls back to Monday's close
        assert_eq!(p.price(), Some(100.0));
        // but Monday vs Monday is not a day's change
        assert_eq!(p.prev_close, None);
        let m = crate::positions::mark_position(crate::positions::InstrumentClass::Spot, 3.0, 90.0, 1.0, &p);
        assert_eq!((m.mark, m.day_pnl), (Some(100.0), None));
        // a live quote during the session keeps the baseline
        let m = quote(104.0, 106.0, tue_open());
        let p = price(Some(&m), &pick_closes(&rows, Some(&nyse()), tue_open()), Some(&nyse()), true, None, tue_open());
        assert_eq!(p.prev_close, Some(100.0));
    }

    #[test]
    fn the_fallback_close_never_comes_from_an_unfinished_session() {
        // a row dated today while today's session is still running is not a close yet
        let rows = [close(date(2026, 12, 1), 120.0), close(date(2026, 11, 30), 100.0)];
        let closes = pick_closes(&rows, Some(&nyse()), tue_open());
        assert_eq!(closes.latest.map(|c| c.session_date), Some(date(2026, 11, 30)));
    }

    #[test]
    fn position_valued_from_close_on_weekend() {
        let rows = [close(date(2026, 12, 4), 105.0)];
        let closes = pick_closes(&rows, Some(&nyse()), saturday());
        // Friday's last quote is stale on Saturday
        let m = quote(200.0, 202.0, utc(2026, 12, 4, 20, 59));
        match price(Some(&m), &closes, Some(&nyse()), true, None, saturday()).valuation {
            Valuation::Priced { price, step, source, delayed, close_date, .. } => {
                assert_eq!((price, step, source.as_str(), delayed, close_date), (105.0, Step::Close, "DATABENTO", false, Some(date(2026, 12, 4))));
            }
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn ibkr_line_limit_is_the_no_price_reason() {
        let none = InstrumentCloses::default();
        let p = price(None, &none, Some(&nyse()), true, Some("IBKR line limit".into()), tue_open());
        assert_eq!(p.valuation, Valuation::NoPrice { reason: "IBKR line limit".into() });
        // a priced listing keeps its price whatever the line book says
        let m = quote(9.0, 11.0, tue_open());
        let p = price(Some(&m), &none, Some(&nyse()), true, Some("IBKR line limit".into()), tue_open());
        assert_eq!(p.price(), Some(10.0));
    }

    #[tokio::test]
    async fn calendars_never_loaded_is_unavailable_and_invalidate_forces_a_reload() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(StdDuration::from_millis(200))
            .connect_lazy("postgres://x:y@127.0.0.1:1/x")
            .unwrap();
        let cache = CalendarCache::default();
        assert!(matches!(cache.get(&pool).await, Err(PricingError::CalendarsUnavailable(_))));
        cache.set_for_test(HashMap::from([("XNYS".to_string(), nyse())]));
        assert!(cache.get(&pool).await.unwrap().contains_key("XNYS"));
        // after invalidate the next read reloads; that fails here, so the last good set is served
        cache.invalidate();
        assert!(cache.get(&pool).await.unwrap().contains_key("XNYS"));
    }

    #[test]
    fn has_source_needs_an_enabled_ranked_product() {
        let policy = VenuePolicy::from_rows(&[("XNYS", "IBKR_TWS", 1, false), ("XCME", "IBKR_TWS", 1, true)]);
        assert!(!has_source(&policy, Some("XNYS")));
        assert!(has_source(&policy, Some("XCME")));
        assert!(!has_source(&policy, Some("XEUR")));
        assert!(!has_source(&policy, None));
    }
}
