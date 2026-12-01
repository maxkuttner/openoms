//! The valuation ladder: mid -> last -> official close -> no price. Pure; the
//! calendar and mark/close inputs are supplied by the caller.

use crate::marks::Mark;
use crate::venue_calendar::VenueCalendar;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc, Weekday};

pub const FRESH_SECS: i64 = 60;
pub const MAX_CLOSE_SESSIONS: u32 = 5;
/// After a session's close instant a mark still belongs to that session for
/// this long: closing auctions print after the bell (LSE uncrosses up to ~5
/// minutes after 16:30, Xetra's closing auction ends around 17:35). Well
/// inside the gap to any venue's next session.
pub const AT_CLOSE_GRACE_SECS: i64 = 600;

#[derive(Clone, Debug, PartialEq)]
pub struct Close {
    pub price: f64,
    pub session_date: NaiveDate,
    pub kind: String,
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step { Mid, Last, Close }

#[derive(Clone, Debug, PartialEq)]
pub enum Valuation {
    Priced {
        price: f64,
        step: Step,
        source: String,
        delayed: bool,
        as_of: DateTime<Utc>,
        close_date: Option<NaiveDate>,
        /// The session's last mark, priced after the venue closed and before its
        /// official close is stored (step `Last`): "at close".
        at_close: bool,
    },
    NoPrice { reason: String },
}

fn is_weekday(d: NaiveDate) -> bool { !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) }

pub(crate) fn trading_day(cal: &VenueCalendar, d: NaiveDate) -> bool { is_weekday(d) && !cal.holidays.contains(&d) }

/// Is the venue trading at `now`? No calendar (crypto) = always open. Weekends
/// (local) and holidays are closed. For an overnight session (open > close) the
/// session's date is the date of its close, so CME's Sunday-evening open belongs
/// to Monday's session and Friday evening to Saturday's (closed).
pub fn venue_open(cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> bool {
    let Some(cal) = cal else { return true };
    if cal.closed { return false; }
    if cal.is_24_7() { return true; }
    let local = now.with_timezone(&cal.tz);
    let (day, t) = (local.date_naive(), local.time());
    match (cal.open, cal.close) {
        (Some(open), Some(close)) if open > close => {
            let session = if t >= open { day + Duration::days(1) } else if t < close { day } else { return false };
            trading_day(cal, session)
        }
        (Some(open), Some(close)) => trading_day(cal, day) && t >= open && t < close,
        _ => trading_day(cal, day),
    }
}

/// Number of venue sessions that have closed after `date`'s session, up to `now`.
/// Without a calendar, calendar days.
pub fn sessions_since(cal: Option<&VenueCalendar>, date: NaiveDate, now: DateTime<Utc>) -> u32 {
    let cal = cal.filter(|c| !c.is_24_7());
    let Some(cal) = cal else {
        return (now.date_naive() - date).num_days().max(0) as u32;
    };
    let local = now.with_timezone(&cal.tz);
    let mut n = 0;
    let mut d = date + Duration::days(1);
    while d <= local.date_naive() {
        if trading_day(cal, d) {
            let closed = match cal.close {
                Some(c) => match cal.tz.from_local_datetime(&d.and_time(c)).earliest() {
                    Some(at) => at <= local,
                    None => false,
                },
                None => d < local.date_naive(),
            };
            if closed { n += 1; }
        }
        d += Duration::days(1);
    }
    n
}

/// Instant the given session closed, for `as_of` on a close.
pub(crate) fn session_close_instant(cal: Option<&VenueCalendar>, date: NaiveDate) -> DateTime<Utc> {
    // a 24/7 calendar (or none) closes its UTC-day session at the next 00:00 UTC,
    // whatever stray close time its row carries
    if let Some(cal) = cal.filter(|c| !c.is_24_7()) {
        if let Some(c) = cal.close {
            if let Some(at) = cal.tz.from_local_datetime(&date.and_time(c)).earliest() {
                return at.with_timezone(&Utc);
            }
        }
    }
    Utc.from_utc_datetime(&(date + Duration::days(1)).and_hms_opt(0, 0, 0).unwrap())
}

/// Instant the given session opened. An overnight session (open > close)
/// opens the evening before its date (CME's Monday opens Sunday 17:00).
pub(crate) fn session_open_instant(cal: &VenueCalendar, date: NaiveDate) -> Option<DateTime<Utc>> {
    let (open, close) = (cal.open?, cal.close?);
    let day = if open > close { date - Duration::days(1) } else { date };
    cal.tz.from_local_datetime(&day.and_time(open)).earliest().map(|at| at.with_timezone(&Utc))
}

/// The venue session `ts` belongs to: from its open to its close plus
/// [`AT_CLOSE_GRACE_SECS`]. None outside every session (pre-market, a weekend)
/// and for a venue without sessions (no calendar, 24/7, unreadable).
pub fn session_of(cal: Option<&VenueCalendar>, ts: DateTime<Utc>) -> Option<NaiveDate> {
    let cal = cal.filter(|c| !c.is_24_7() && !c.closed)?;
    let day = ts.with_timezone(&cal.tz).date_naive();
    [day, day + Duration::days(1)].into_iter().find(|&s| {
        trading_day(cal, s)
            && session_open_instant(cal, s).is_some_and(|o| o <= ts)
            && ts <= session_close_instant(Some(cal), s) + Duration::seconds(AT_CLOSE_GRACE_SECS)
    })
}

/// A listing's last mark of one venue session (the mark store keeps it beside
/// the latest mark, so an after-hours quote cannot replace it).
#[derive(Clone, Copy, Debug)]
pub struct SessionMark<'a> {
    pub session: NaiveDate,
    pub mark: &'a Mark,
    /// Its product's stream has been live continuously since this mark.
    pub live_since: bool,
}

/// The mark as a valuation at `step`: its mid when two-sided, else its last trade.
fn from_mark(m: &Mark, at_close: bool) -> Option<Valuation> {
    // a bid of 0 with ask > 0 is two-sided on purpose (deep OTM options), as in mark_router
    let (price, step) = if m.is_two_sided() {
        (m.mid(), if at_close { Step::Last } else { Step::Mid })
    } else {
        (m.last?, Step::Last)
    };
    Some(Valuation::Priced { price, step, source: m.source.to_string(), delayed: m.delayed, as_of: m.ts, close_date: None, at_close })
}

/// mid -> last -> official close -> no price.
///
/// While the venue is open a mark counts when it is fresh: at most
/// `FRESH_SECS` old, or older but `live_since_mark` (its product's stream has
/// been live, heartbeat fresh, continuously since the mark: a quiet book, not a
/// dead feed) and from the current session (at the open, yesterday's last
/// mark is not a quiet book).
///
/// After the venue closes, until the official close of the session that just
/// ended is stored, that session's last mark (`session_mark`, tagged with its
/// session by [`session_of`]) prices it ("at close", step `Last`) when it was
/// fresh at the close by the same rule. A mark of any other session never
/// counts.
///
/// `has_source` says whether the venue has any enabled product (for the
/// no-price reason).
pub fn resolve(
    mark: Option<&Mark>,
    session_mark: Option<SessionMark>,
    close: Option<&Close>,
    cal: Option<&VenueCalendar>,
    has_source: bool,
    live_since_mark: bool,
    now: DateTime<Utc>,
) -> Valuation {
    let open = venue_open(cal, now);
    if let Some(m) = mark.filter(|_| open) {
        // a mark stamped in the future (clock skew beyond 5s) is not fresh
        let age = (now - m.ts).num_seconds();
        let this_session = session_of(cal, now).is_none_or(|s| session_of(cal, m.ts) == Some(s));
        if age >= -5 && (age <= FRESH_SECS || (live_since_mark && this_session)) {
            if let Some(v) = from_mark(m, false) {
                return v;
            }
        }
    }
    if let Some(v) = session_mark.filter(|_| !open).and_then(|sm| at_close(sm, close, cal, now)) {
        return v;
    }
    // a non-finite or zero close is no close (negative is legal for futures)
    let close = close.filter(|c| c.price.is_finite() && c.price != 0.0);
    match close {
        Some(c) if sessions_since(cal, c.session_date, now) > MAX_CLOSE_SESSIONS => {
            Valuation::NoPrice { reason: "close older than 5 sessions".into() }
        }
        Some(c) => Valuation::Priced {
            price: c.price,
            step: Step::Close,
            source: c.source.clone(),
            delayed: false,
            as_of: session_close_instant(cal, c.session_date),
            close_date: Some(c.session_date),
            at_close: false,
        },
        None => Valuation::NoPrice {
            reason: if has_source { "no quote and no close" } else { "no data source set up" }.into(),
        },
    }
}

/// The just-ended session's last mark, while its official close is not stored.
fn at_close(sm: SessionMark, close: Option<&Close>, cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> Option<Valuation> {
    let cal = cal.filter(|c| !c.is_24_7() && !c.closed)?;
    let session = crate::closes::closed_session(Some(cal), now, Duration::zero())?;
    if sm.session != session || close.is_some_and(|c| c.session_date >= session) {
        return None; // another session's mark, or the official close is in
    }
    let closed_at = session_close_instant(Some(cal), session);
    let fresh_at_close = (closed_at - sm.mark.ts).num_seconds() <= FRESH_SECS || sm.live_since;
    fresh_at_close.then(|| from_mark(sm.mark, true)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveTime;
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
    fn quote(bid: f64, ask: f64, last: Option<f64>, ts: DateTime<Utc>) -> Mark {
        Mark { bid, ask, last, ts, source: "TEST", delayed: false }
    }
    fn close(day: NaiveDate) -> Close {
        Close { price: 99.0, session_date: day, kind: "OFFICIAL".into(), source: "DBEQ".into() }
    }
    // Tue 2026-12-01 11:00 New York = 16:00 UTC
    fn tue_open() -> DateTime<Utc> { utc(2026, 12, 1, 16, 0) }

    #[test]
    fn a_24_7_calendar_closes_at_utc_midnight_whatever_its_close_time() {
        let cal = VenueCalendar { tz: chrono_tz::America::New_York, open: None, close: Some(t(16, 0)), holidays: BTreeSet::new(), closed: false };
        assert_eq!(session_close_instant(Some(&cal), date(2026, 12, 1)), utc(2026, 12, 2, 0, 0));
        assert_eq!(session_close_instant(None, date(2026, 12, 1)), utc(2026, 12, 2, 0, 0));
        assert_eq!(session_close_instant(Some(&nyse()), date(2026, 12, 1)), utc(2026, 12, 1, 21, 0));
    }

    #[test]
    fn fresh_two_sided_quote_is_mid() {
        let now = tue_open();
        let m = quote(100.0, 102.0, Some(50.0), now - Duration::seconds(10));
        match resolve(Some(&m), None, None, Some(&nyse()), true, false, now) {
            Valuation::Priced { price, step, source, delayed, as_of, close_date, at_close } => {
                assert_eq!((price, step, source.as_str(), delayed, as_of, close_date, at_close), (101.0, Step::Mid, "TEST", false, m.ts, None, false));
            }
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn stale_quote_while_open_falls_to_close() {
        let now = tue_open();
        let m = quote(100.0, 102.0, None, now - Duration::seconds(600));
        let c = close(date(2026, 11, 30));
        match resolve(Some(&m), None, Some(&c), Some(&nyse()), true, false, now) {
            Valuation::Priced { price, step, delayed, close_date, source, .. } => {
                assert_eq!((price, step, delayed, close_date, source.as_str()), (99.0, Step::Close, false, Some(c.session_date), "DBEQ"));
            }
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn last_only_is_last() {
        let now = tue_open();
        let m = quote(0.0, 0.0, Some(55.5), now - Duration::seconds(5));
        match resolve(Some(&m), None, None, Some(&nyse()), true, false, now) {
            Valuation::Priced { price, step, .. } => assert_eq!((price, step), (55.5, Step::Last)),
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn weekend_stock_uses_friday_close() {
        // Sat 2026-11-28 10:00 New York, a fresh-looking quote must be ignored
        let now = utc(2026, 11, 28, 15, 0);
        let m = quote(100.0, 102.0, None, now - Duration::seconds(5));
        let c = close(date(2026, 11, 27));
        assert!(!venue_open(Some(&nyse()), now));
        match resolve(Some(&m), None, Some(&c), Some(&nyse()), true, false, now) {
            Valuation::Priced { step, price, .. } => assert_eq!((step, price), (Step::Close, 99.0)),
            v => panic!("{v:?}"),
        }
        assert_eq!(sessions_since(Some(&nyse()), date(2026, 11, 27), now), 0);
    }

    #[test]
    fn cme_evening_is_open() {
        let cal = cme();
        // Tue 2026-12-01 20:00 CT = Wed 02:00 UTC
        assert!(venue_open(Some(&cal), utc(2026, 12, 2, 2, 0)));
        // Tue 16:30 CT = 22:30 UTC: maintenance break
        assert!(!venue_open(Some(&cal), utc(2026, 12, 1, 22, 30)));
        // Tue 10:00 CT open
        assert!(venue_open(Some(&cal), utc(2026, 12, 1, 16, 0)));
        // Fri 20:00 CT closed; Sat closed; Sun 16:00 CT closed; Sun 18:00 CT open
        assert!(!venue_open(Some(&cal), utc(2026, 12, 5, 2, 0)));
        assert!(!venue_open(Some(&cal), utc(2026, 12, 5, 18, 0)));
        assert!(!venue_open(Some(&cal), utc(2026, 12, 6, 22, 0)));
        assert!(venue_open(Some(&cal), utc(2026, 12, 7, 0, 0)));
    }

    #[test]
    fn holiday_is_closed() {
        let mut cal = nyse();
        cal.holidays.insert(date(2026, 12, 1));
        assert!(!venue_open(Some(&cal), tue_open()));
    }

    #[test]
    fn crypto_has_no_calendar_and_is_always_open() {
        assert!(venue_open(None, utc(2026, 11, 28, 3, 0)));
        let now = utc(2026, 11, 28, 3, 0);
        let m = quote(10.0, 12.0, None, now - Duration::seconds(1));
        assert!(matches!(resolve(Some(&m), None, None, None, true, false, now), Valuation::Priced { step: Step::Mid, .. }));
        // no calendar: calendar days
        assert_eq!(sessions_since(None, date(2026, 11, 25), now), 3);
    }

    #[test]
    fn sessions_since_counts_closed_sessions() {
        let cal = nyse();
        // Friday close, Tuesday after close (17:00 NY = 22:00 UTC) -> Mon, Tue
        assert_eq!(sessions_since(Some(&cal), date(2026, 11, 27), utc(2026, 12, 1, 22, 0)), 2);
        // Tuesday before close -> only Monday
        assert_eq!(sessions_since(Some(&cal), date(2026, 11, 27), utc(2026, 12, 1, 16, 0)), 1);
    }

    #[test]
    fn close_older_than_5_sessions_is_no_price() {
        let now = utc(2026, 12, 8, 22, 0); // Tue after close
        let c = close(date(2026, 11, 27)); // 7 sessions
        assert_eq!(
            resolve(None, None, Some(&c), Some(&nyse()), true, false, now),
            Valuation::NoPrice { reason: "close older than 5 sessions".into() }
        );
        // exactly 5 is still fine
        let c = close(date(2026, 12, 1));
        assert!(matches!(resolve(None, None, Some(&c), Some(&nyse()), true, false, now), Valuation::Priced { step: Step::Close, .. }));
    }

    #[test]
    fn nothing_is_no_price() {
        let now = tue_open();
        assert_eq!(resolve(None, None, None, Some(&nyse()), true, false, now), Valuation::NoPrice { reason: "no quote and no close".into() });
        assert_eq!(resolve(None, None, None, Some(&nyse()), false, false, now), Valuation::NoPrice { reason: "no data source set up".into() });
    }

    #[test]
    fn delayed_mark_keeps_delayed_flag() {
        let now = tue_open();
        let mut m = quote(100.0, 102.0, None, now);
        m.delayed = true;
        assert!(matches!(resolve(Some(&m), None, None, None, true, false, now), Valuation::Priced { delayed: true, step: Step::Mid, .. }));
        let mut l = quote(0.0, 0.0, Some(5.0), now);
        l.delayed = true;
        assert!(matches!(resolve(Some(&l), None, None, None, true, false, now), Valuation::Priced { delayed: true, step: Step::Last, .. }));
    }

    #[test]
    fn calendar_without_open_time_is_24_7() {
        let cal = VenueCalendar { tz: chrono_tz::UTC, open: None, close: None, holidays: BTreeSet::new(), closed: false };
        let sat = utc(2026, 11, 28, 12, 0);
        assert!(venue_open(Some(&cal), sat));
        assert_eq!(sessions_since(Some(&cal), date(2026, 11, 25), sat), 3);
        let m = quote(10.0, 12.0, None, sat - Duration::seconds(1));
        assert!(matches!(resolve(Some(&m), None, None, Some(&cal), true, false, sat), Valuation::Priced { step: Step::Mid, .. }));
    }

    #[test]
    fn inconsistent_open_close_is_24_7() {
        let sat = utc(2026, 11, 28, 12, 0);
        let mut cal = nyse();
        cal.close = None;
        assert!(venue_open(Some(&cal), sat));
        cal.open = Some(t(16, 0));
        cal.close = Some(t(16, 0));
        assert!(venue_open(Some(&cal), sat));
    }

    #[test]
    fn unknown_timezone_venue_is_closed() {
        let mut cal = nyse();
        cal.closed = true;
        assert!(!venue_open(Some(&cal), tue_open()));
    }

    #[test]
    fn bad_close_price_is_no_close() {
        let now = tue_open();
        for p in [0.0, f64::NAN, f64::INFINITY] {
            let mut c = close(date(2026, 11, 30));
            c.price = p;
            assert_eq!(resolve(None, None, Some(&c), Some(&nyse()), true, false, now), Valuation::NoPrice { reason: "no quote and no close".into() });
        }
        let mut c = close(date(2026, 11, 30));
        c.price = -3.0;
        assert!(matches!(resolve(None, None, Some(&c), Some(&nyse()), true, false, now), Valuation::Priced { step: Step::Close, price, .. } if price == -3.0));
    }

    #[test]
    fn future_dated_mark_is_not_fresh() {
        let now = tue_open();
        let m = quote(100.0, 102.0, None, now + Duration::seconds(30));
        assert!(matches!(resolve(Some(&m), None, None, Some(&nyse()), true, false, now), Valuation::NoPrice { .. }));
        let ok = quote(100.0, 102.0, None, now + Duration::seconds(3));
        assert!(matches!(resolve(Some(&ok), None, None, Some(&nyse()), true, false, now), Valuation::Priced { step: Step::Mid, .. }));
    }

    // ---- quiet books (Ruling 12) -------------------------------------------------------------

    #[test]
    fn a_quiet_book_on_a_live_stream_stays_mid() {
        let now = tue_open();
        let m = quote(100.0, 102.0, None, now - Duration::seconds(600));
        let c = close(date(2026, 11, 30));
        // the stream has been live since the mark: the book is just quiet
        assert!(matches!(resolve(Some(&m), None, Some(&c), Some(&nyse()), true, true, now), Valuation::Priced { step: Step::Mid, price, .. } if price == 101.0));
        // a last-only mark too
        let l = quote(0.0, 0.0, Some(55.0), now - Duration::seconds(600));
        assert!(matches!(resolve(Some(&l), None, Some(&c), Some(&nyse()), true, true, now), Valuation::Priced { step: Step::Last, at_close: false, .. }));
        // a dead stream falls to the close after 60 s
        assert!(matches!(resolve(Some(&m), None, Some(&c), Some(&nyse()), true, false, now), Valuation::Priced { step: Step::Close, .. }));
    }

    /// At the open, yesterday's last mark on a still-live stream is no quiet book.
    #[test]
    fn a_quiet_book_never_reaches_back_before_the_sessions_open() {
        let c = close(date(2026, 11, 30));
        // Tue 09:31 New York; Monday 15:59 mark, stream live since
        let now = utc(2026, 12, 1, 14, 31);
        let monday = quote(100.0, 102.0, None, utc(2026, 11, 30, 20, 59));
        assert!(matches!(resolve(Some(&monday), None, Some(&c), Some(&nyse()), true, true, now), Valuation::Priced { step: Step::Close, .. }));
        // nor a pre-market quote
        let pre = quote(100.0, 102.0, None, utc(2026, 12, 1, 14, 0));
        assert!(matches!(resolve(Some(&pre), None, Some(&c), Some(&nyse()), true, true, now), Valuation::Priced { step: Step::Close, .. }));
        // CME reopening 17:00 CT: the 15:59 CT mark is the previous session's
        let cme_now = utc(2026, 12, 1, 23, 5); // Tue 17:05 CT, Wednesday's session
        let before_break = quote(10.0, 12.0, None, utc(2026, 12, 1, 21, 59));
        assert!(matches!(resolve(Some(&before_break), None, None, Some(&cme()), true, true, cme_now), Valuation::NoPrice { .. }));
        // crypto has no sessions: no bound
        let old = quote(10.0, 12.0, None, utc(2026, 11, 28, 3, 0) - Duration::seconds(900));
        assert!(matches!(resolve(Some(&old), None, None, None, true, true, utc(2026, 11, 28, 3, 0)), Valuation::Priced { step: Step::Mid, .. }));
    }

    #[test]
    fn session_of_tags_a_mark_with_its_session() {
        let n = nyse();
        assert_eq!(session_of(Some(&n), utc(2026, 12, 1, 16, 0)), Some(date(2026, 12, 1)));
        // inside the grace after the bell: still Tuesday's
        assert_eq!(session_of(Some(&n), utc(2026, 12, 1, 21, 9)), Some(date(2026, 12, 1)));
        // after-hours past the grace, pre-market, weekend: no session
        assert_eq!(session_of(Some(&n), utc(2026, 12, 1, 21, 11)), None);
        assert_eq!(session_of(Some(&n), utc(2026, 12, 2, 14, 0)), None);
        assert_eq!(session_of(Some(&n), utc(2026, 12, 5, 16, 0)), None);
        // CME's Tuesday evening belongs to Wednesday's session
        assert_eq!(session_of(Some(&cme()), utc(2026, 12, 2, 2, 0)), Some(date(2026, 12, 2)));
        assert_eq!(session_of(None, utc(2026, 12, 2, 2, 0)), None);
    }

    // ---- at close (Rulings 11, 16) -----------------------------------------------------------

    // Tue 2026-12-01 16:05 New York = 21:05 UTC; the bell rang at 21:00 UTC.
    fn tue_after_close() -> DateTime<Utc> { utc(2026, 12, 1, 21, 5) }
    fn bell() -> DateTime<Utc> { utc(2026, 12, 1, 21, 0) }
    fn tue(m: &Mark) -> SessionMark<'_> { SessionMark { session: date(2026, 12, 1), mark: m, live_since: false } }

    #[test]
    fn after_the_close_the_sessions_last_mark_prices_at_close() {
        let m = quote(100.0, 102.0, Some(101.5), bell() - Duration::seconds(2));
        let monday = close(date(2026, 11, 30));
        match resolve(Some(&m), Some(tue(&m)), Some(&monday), Some(&nyse()), true, false, tue_after_close()) {
            Valuation::Priced { price, step, at_close, as_of, close_date, source, .. } => {
                assert_eq!((price, step, at_close, as_of, close_date, source.as_str()), (101.0, Step::Last, true, m.ts, None, "TEST"));
            }
            v => panic!("{v:?}"),
        }
        // last-only: its last trade
        let l = quote(0.0, 0.0, Some(55.0), bell() - Duration::seconds(2));
        assert!(matches!(resolve(None, Some(tue(&l)), None, Some(&nyse()), true, false, tue_after_close()), Valuation::Priced { price, step: Step::Last, at_close: true, .. } if price == 55.0));
    }

    /// Finding A: an after-hours quote replaces the latest mark, not the session's.
    #[test]
    fn an_after_hours_quote_does_not_replace_the_sessions_last_mark() {
        let in_session = quote(100.0, 102.0, None, bell() - Duration::seconds(2));
        let after_hours = quote(90.0, 92.0, None, utc(2026, 12, 1, 21, 4));
        let monday = close(date(2026, 11, 30));
        let v = resolve(Some(&after_hours), Some(tue(&in_session)), Some(&monday), Some(&nyse()), true, true, tue_after_close());
        assert!(matches!(v, Valuation::Priced { price, step: Step::Last, at_close: true, .. } if price == 101.0), "{v:?}");
    }

    /// Ruling 16: a closing-auction print minutes after the bell is the session's.
    #[test]
    fn a_closing_auction_print_inside_the_grace_prices_at_close() {
        let lse = VenueCalendar { tz: chrono_tz::Europe::London, open: Some(t(8, 0)), close: Some(t(16, 30)), holidays: BTreeSet::new(), closed: false };
        let uncross = quote(0.0, 0.0, Some(7.5), utc(2026, 12, 1, 16, 35));
        assert_eq!(session_of(Some(&lse), uncross.ts), Some(date(2026, 12, 1)));
        let sm = SessionMark { session: date(2026, 12, 1), mark: &uncross, live_since: false };
        let v = resolve(Some(&uncross), Some(sm), None, Some(&lse), true, false, utc(2026, 12, 1, 16, 50));
        assert!(matches!(v, Valuation::Priced { price, at_close: true, .. } if price == 7.5), "{v:?}");
    }

    #[test]
    fn once_the_official_close_is_stored_it_takes_over() {
        let m = quote(100.0, 102.0, None, bell() - Duration::seconds(2));
        let tuesday = close(date(2026, 12, 1));
        assert!(matches!(
            resolve(Some(&m), Some(tue(&m)), Some(&tuesday), Some(&nyse()), true, false, tue_after_close()),
            Valuation::Priced { step: Step::Close, at_close: false, close_date: Some(d), .. } if d == date(2026, 12, 1)
        ));
    }

    /// A mark of another session never prices at close, the grace window included.
    #[test]
    fn a_mark_from_another_session_never_prices_at_close() {
        // Monday 16:01: inside Monday's grace, so Monday's mark, never Tuesday's
        let m = quote(100.0, 102.0, None, utc(2026, 11, 30, 21, 1));
        assert_eq!(session_of(Some(&nyse()), m.ts), Some(date(2026, 11, 30)));
        let sm = SessionMark { session: date(2026, 11, 30), mark: &m, live_since: true };
        let friday = close(date(2026, 11, 27));
        assert!(matches!(resolve(Some(&m), Some(sm), Some(&friday), Some(&nyse()), true, true, tue_after_close()), Valuation::Priced { step: Step::Close, .. }));
        // on Saturday, Friday's last mark is at close only while Friday's close is missing
        let fri = quote(200.0, 202.0, None, utc(2026, 12, 4, 20, 59));
        let sm = SessionMark { session: date(2026, 12, 4), mark: &fri, live_since: false };
        let sat = utc(2026, 12, 5, 15, 0);
        assert!(matches!(resolve(Some(&fri), Some(sm), Some(&close(date(2026, 12, 3))), Some(&nyse()), true, false, sat), Valuation::Priced { at_close: true, .. }));
        assert!(matches!(resolve(Some(&fri), Some(sm), Some(&close(date(2026, 12, 4))), Some(&nyse()), true, false, sat), Valuation::Priced { step: Step::Close, .. }));
    }

    #[test]
    fn a_mark_stale_at_the_bell_is_not_at_close() {
        let monday = close(date(2026, 11, 30));
        // the feed died at 13:00: its 13:00 mark is no closing price
        let dead = quote(100.0, 102.0, None, utc(2026, 12, 1, 18, 0));
        assert!(matches!(resolve(Some(&dead), Some(tue(&dead)), Some(&monday), Some(&nyse()), true, false, tue_after_close()), Valuation::Priced { step: Step::Close, .. }));
        // unless the stream stayed live since (a quiet book)
        let quiet = SessionMark { live_since: true, ..tue(&dead) };
        assert!(matches!(resolve(Some(&dead), Some(quiet), Some(&monday), Some(&nyse()), true, true, tue_after_close()), Valuation::Priced { at_close: true, .. }));
    }

    #[test]
    fn crypto_never_prices_at_close() {
        let now = utc(2026, 12, 2, 0, 5);
        let m = quote(10.0, 12.0, None, now - Duration::seconds(600));
        let c = close(date(2026, 12, 1));
        let sm = SessionMark { session: date(2026, 12, 1), mark: &m, live_since: false };
        assert!(matches!(resolve(Some(&m), Some(sm), Some(&c), None, true, false, now), Valuation::Priced { step: Step::Close, .. }));
    }
}
