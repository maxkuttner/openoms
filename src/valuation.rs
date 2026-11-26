//! The valuation ladder: mid -> last -> official close -> no price. Pure; the
//! calendar and mark/close inputs are supplied by the caller.

use crate::marks::Mark;
use crate::venue_calendar::VenueCalendar;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc, Weekday};

pub const FRESH_SECS: i64 = 60;
pub const MAX_CLOSE_SESSIONS: u32 = 5;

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

/// mid -> last -> official close -> no price. A quote counts only while the
/// venue is open and the mark is at most `FRESH_SECS` old. `has_source` says
/// whether the venue has any enabled product (for the no-price reason).
pub fn resolve(
    mark: Option<&Mark>,
    close: Option<&Close>,
    cal: Option<&VenueCalendar>,
    has_source: bool,
    now: DateTime<Utc>,
) -> Valuation {
    if let Some(m) = mark {
        // a mark stamped in the future (clock skew beyond 5s) is not fresh
        let age = (now - m.ts).num_seconds();
        let fresh = (-5..=FRESH_SECS).contains(&age);
        if fresh && venue_open(cal, now) {
            // a bid of 0 with ask > 0 is two-sided on purpose (deep OTM options), as in mark_router
            if m.is_two_sided() {
                return Valuation::Priced { price: m.mid(), step: Step::Mid, source: m.source.to_string(), delayed: m.delayed, as_of: m.ts, close_date: None };
            }
            if let Some(last) = m.last {
                return Valuation::Priced { price: last, step: Step::Last, source: m.source.to_string(), delayed: m.delayed, as_of: m.ts, close_date: None };
            }
        }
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
        },
        None => Valuation::NoPrice {
            reason: if has_source { "no quote and no close" } else { "no data source set up" }.into(),
        },
    }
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
        match resolve(Some(&m), None, Some(&nyse()), true, now) {
            Valuation::Priced { price, step, source, delayed, as_of, close_date } => {
                assert_eq!((price, step, source.as_str(), delayed, as_of, close_date), (101.0, Step::Mid, "TEST", false, m.ts, None));
            }
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn stale_quote_while_open_falls_to_close() {
        let now = tue_open();
        let m = quote(100.0, 102.0, None, now - Duration::seconds(600));
        let c = close(date(2026, 11, 30));
        match resolve(Some(&m), Some(&c), Some(&nyse()), true, now) {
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
        match resolve(Some(&m), None, Some(&nyse()), true, now) {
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
        match resolve(Some(&m), Some(&c), Some(&nyse()), true, now) {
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
        assert!(matches!(resolve(Some(&m), None, None, true, now), Valuation::Priced { step: Step::Mid, .. }));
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
            resolve(None, Some(&c), Some(&nyse()), true, now),
            Valuation::NoPrice { reason: "close older than 5 sessions".into() }
        );
        // exactly 5 is still fine
        let c = close(date(2026, 12, 1));
        assert!(matches!(resolve(None, Some(&c), Some(&nyse()), true, now), Valuation::Priced { step: Step::Close, .. }));
    }

    #[test]
    fn nothing_is_no_price() {
        let now = tue_open();
        assert_eq!(resolve(None, None, Some(&nyse()), true, now), Valuation::NoPrice { reason: "no quote and no close".into() });
        assert_eq!(resolve(None, None, Some(&nyse()), false, now), Valuation::NoPrice { reason: "no data source set up".into() });
    }

    #[test]
    fn delayed_mark_keeps_delayed_flag() {
        let now = tue_open();
        let mut m = quote(100.0, 102.0, None, now);
        m.delayed = true;
        assert!(matches!(resolve(Some(&m), None, None, true, now), Valuation::Priced { delayed: true, step: Step::Mid, .. }));
        let mut l = quote(0.0, 0.0, Some(5.0), now);
        l.delayed = true;
        assert!(matches!(resolve(Some(&l), None, None, true, now), Valuation::Priced { delayed: true, step: Step::Last, .. }));
    }

    #[test]
    fn calendar_without_open_time_is_24_7() {
        let cal = VenueCalendar { tz: chrono_tz::UTC, open: None, close: None, holidays: BTreeSet::new(), closed: false };
        let sat = utc(2026, 11, 28, 12, 0);
        assert!(venue_open(Some(&cal), sat));
        assert_eq!(sessions_since(Some(&cal), date(2026, 11, 25), sat), 3);
        let m = quote(10.0, 12.0, None, sat - Duration::seconds(1));
        assert!(matches!(resolve(Some(&m), None, Some(&cal), true, sat), Valuation::Priced { step: Step::Mid, .. }));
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
            assert_eq!(resolve(None, Some(&c), Some(&nyse()), true, now), Valuation::NoPrice { reason: "no quote and no close".into() });
        }
        let mut c = close(date(2026, 11, 30));
        c.price = -3.0;
        assert!(matches!(resolve(None, Some(&c), Some(&nyse()), true, now), Valuation::Priced { step: Step::Close, price, .. } if price == -3.0));
    }

    #[test]
    fn future_dated_mark_is_not_fresh() {
        let now = tue_open();
        let m = quote(100.0, 102.0, None, now + Duration::seconds(30));
        assert!(matches!(resolve(Some(&m), None, Some(&nyse()), true, now), Valuation::NoPrice { .. }));
        let ok = quote(100.0, 102.0, None, now + Duration::seconds(3));
        assert!(matches!(resolve(Some(&ok), None, Some(&nyse()), true, now), Valuation::Priced { step: Step::Mid, .. }));
    }
}
