//! Venue trading calendars, loaded once from the `calendar` tables and kept in
//! memory. All DB access for the valuation ladder lives here; `valuation.rs` stays pure.

use chrono::{NaiveDate, NaiveTime};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashMap};

/// Trading hours of one venue in its own timezone. `open > close` means the
/// session wraps overnight (open the previous evening, close the next day); the
/// session's date is then the date of its close.
#[derive(Clone, Debug)]
pub struct VenueCalendar {
    pub tz: chrono_tz::Tz,
    pub open: Option<NaiveTime>,
    pub close: Option<NaiveTime>,
    pub holidays: BTreeSet<NaiveDate>,
    /// Set when the row's timezone could not be parsed: the venue is treated as
    /// closed (never silently 24/7) until the row is fixed.
    pub closed: bool,
}

impl VenueCalendar {
    /// 24/7 venues (crypto): no `open_time`, per migration 0030. A row with
    /// `open` set but `close` NULL, or `open == close`, is invalid and is also
    /// treated as 24/7 (`load_all` warns about it).
    pub fn is_24_7(&self) -> bool {
        match (self.open, self.close) {
            (None, _) | (_, None) => true,
            (Some(o), Some(c)) => o == c,
        }
    }

    pub fn is_valid(&self) -> bool {
        match (self.open, self.close) {
            (None, None) => true,
            (Some(o), Some(c)) => o != c,
            _ => false,
        }
    }
}

/// Every venue that has a calendar row, keyed by venue code (MIC). A venue
/// absent from the map (crypto) is open 24/7. A row with an unknown timezone is kept as closed, with a warning.
pub async fn load_all(pool: &PgPool) -> Result<HashMap<String, VenueCalendar>, sqlx::Error> {
    let rows: Vec<(uuid::Uuid, String, String, Option<NaiveTime>, Option<NaiveTime>)> = sqlx::query_as(
        "SELECT c.id, v.code, c.timezone, c.open_time, c.close_time
           FROM public.calendar c JOIN public.venue v ON v.id = c.venue_id",
    )
    .fetch_all(pool)
    .await?;
    let holidays: Vec<(uuid::Uuid, NaiveDate)> =
        sqlx::query_as("SELECT calendar_id, date FROM public.calendar_holiday")
            .fetch_all(pool)
            .await?;
    let mut by_cal: HashMap<uuid::Uuid, BTreeSet<NaiveDate>> = HashMap::new();
    for (id, d) in holidays {
        by_cal.entry(id).or_default().insert(d);
    }
    let mut out = HashMap::new();
    for (id, code, tz, open, close) in rows {
        let holidays = by_cal.remove(&id).unwrap_or_default();
        let cal = match tz.parse::<chrono_tz::Tz>() {
            Ok(tz) => VenueCalendar { tz, open, close, holidays, closed: false },
            Err(_) => {
                tracing::warn!(venue = %code, timezone = %tz, "calendar has unknown timezone; venue treated as closed");
                VenueCalendar { tz: chrono_tz::UTC, open, close, holidays, closed: true }
            }
        };
        if !cal.is_valid() {
            tracing::warn!(venue = %code, "calendar has inconsistent open/close times; venue treated as 24/7");
        }
        out.insert(code, cal);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn load_all_reads_seeded_calendars() {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL");
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
        let code = format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let venue_id: uuid::Uuid = sqlx::query_scalar("INSERT INTO public.venue (code, name) VALUES ($1, 'test') RETURNING id")
            .bind(&code).fetch_one(&pool).await.unwrap();
        let cal_id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO public.calendar (code, venue_id, timezone, open_time, close_time)
             VALUES ($1, $2, 'America/New_York', '09:30', '16:00') RETURNING id")
            .bind(&code).bind(venue_id).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO public.calendar_holiday (calendar_id, date) VALUES ($1, '2026-12-25')")
            .bind(cal_id).execute(&pool).await.unwrap();

        let cals = load_all(&pool).await.unwrap();
        let mine = cals.get(&code).expect("test calendar loaded");
        assert_eq!(mine.tz, chrono_tz::America::New_York);
        assert_eq!(mine.open, NaiveTime::from_hms_opt(9, 30, 0));
        assert_eq!(mine.close, NaiveTime::from_hms_opt(16, 0, 0));
        assert!(mine.holidays.contains(&NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()));
        let cme = cals.get("XCME").expect("seeded XCME calendar");
        assert_eq!(cme.open, NaiveTime::from_hms_opt(17, 0, 0));
        assert_eq!(cme.close, NaiveTime::from_hms_opt(16, 0, 0));
        assert!(!cals.contains_key("NOSUCHVENUE"));

        sqlx::query("DELETE FROM public.calendar WHERE id = $1").bind(cal_id).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM public.venue WHERE id = $1").bind(venue_id).execute(&pool).await.unwrap();
    }
}
