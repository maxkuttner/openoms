//! Bar history service: serves a listing's bars of any size from the stored
//! tiers (`bar_store`), first filling missing tier buckets from the venue's
//! ranked products. A bucket is missing when it has no stored bar and no
//! recorded fetch covers it (`market_bar_fetch`), the venue calendar says it
//! was open, and it has closed: the still-open bucket is never fetched (the
//! live candle covers it).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Duration, TimeZone, Utc};
use dataprovider::InstrumentRef;
use gateway::md::bars::{aggregate, bucket_key, Bar, BarOrigin, BarSize, BarSource, BarTier};
use gateway::md::products::products;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::warn;

use crate::app_state::AppState;
use crate::bar_store;
use crate::handlers::ApiError;
use crate::valuation::{session_close_instant, session_open_instant, trading_day};
use crate::venue_calendar::VenueCalendar;

/// Honest label when no product can serve history for the listing.
pub const NO_HISTORY: &str = "No bar history from this source";

/// A fetched range past a source's newest bar (or an empty answer) is
/// recorded as covered only once its last bucket ended this long ago, so bars
/// a source publishes late (Databento intraday, daily bars just after the
/// close) are asked for again.
fn settle(tier: BarTier) -> Duration {
    match tier {
        BarTier::M1 | BarTier::H1 => Duration::hours(1),
        BarTier::D1 => Duration::hours(24),
    }
}

/// How far back `limit` may reach for each tier (its retention, 20 years for 1d).
fn lookback(tier: BarTier) -> Duration {
    match tier {
        BarTier::M1 => Duration::days(30),
        BarTier::H1 => Duration::days(365),
        BarTier::D1 => Duration::days(20 * 365),
    }
}

const DEFAULT_LIMIT: usize = 500;
const MAX_LIMIT: usize = 1000;

#[derive(Debug)]
pub struct BarsResult {
    pub bars: Vec<Bar>,
    pub note: Option<String>,
}

#[derive(Debug)]
pub enum BarsError {
    UnknownInstrument,
    Calendars(crate::pricing::PricingError),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for BarsError {
    fn from(e: sqlx::Error) -> Self {
        BarsError::Db(e)
    }
}

type FetchKey = (i64, BarTier, DateTime<Utc>, DateTime<Utc>);

/// A gap fetch's outcome, shared with every caller that waited on it. `Err`
/// is a store failure (the message); a source failing is `Ok(false)`.
type Outcome = Result<bool, String>;
type Cell = Arc<tokio::sync::OnceCell<Outcome>>;

/// History fetches in progress, keyed by (instrument, tier, gap from, gap to):
/// the first caller runs the fetch, concurrent ones await its outcome and
/// never call the sources themselves.
#[derive(Clone, Default)]
pub struct InFlight(Arc<std::sync::Mutex<HashMap<FetchKey, Cell>>>);

/// A caller's hold on one in-flight entry; dropping it (also when the request
/// is cancelled) forgets the entry once nobody else holds it.
struct Hold {
    inflight: InFlight,
    key: FetchKey,
    cell: Cell,
}

impl InFlight {
    fn hold(&self, key: FetchKey) -> Hold {
        let cell = self.0.lock().unwrap().entry(key).or_default().clone();
        Hold { inflight: self.clone(), key, cell }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut map = self.inflight.0.lock().unwrap_or_else(|e| e.into_inner());
        // the map's handle and ours
        if Arc::strong_count(&self.cell) <= 2 {
            map.remove(&self.key);
        }
    }
}

fn tier_size(tier: BarTier) -> BarSize {
    match tier {
        BarTier::M1 => BarSize::M1,
        BarTier::H1 => BarSize::H1,
        BarTier::D1 => BarSize::D1,
    }
}

/// When a venue trades, as far as gap detection is concerned.
enum Hours<'a> {
    /// No calendar, a 24/7 one, or one that cannot be read: every bucket counts.
    Always,
    /// Regular sessions `[open, close)` around the requested range, ascending.
    Sessions(&'a VenueCalendar, Vec<(DateTime<Utc>, DateTime<Utc>)>),
}

impl<'a> Hours<'a> {
    fn new(cal: Option<&'a VenueCalendar>, from: DateTime<Utc>, to: DateTime<Utc>) -> Hours<'a> {
        let Some(cal) = cal.filter(|c| !c.is_24_7() && !c.closed) else { return Hours::Always };
        let mut windows = Vec::new();
        let mut d = from.with_timezone(&cal.tz).date_naive() - Duration::days(1);
        let last = to.with_timezone(&cal.tz).date_naive() + Duration::days(1);
        while d <= last {
            if trading_day(cal, d) {
                if let Some(open) = session_open_instant(cal, d) {
                    windows.push((open, session_close_instant(Some(cal), d)));
                }
            }
            d += Duration::days(1);
        }
        Hours::Sessions(cal, windows)
    }

    fn calendar(&self) -> Option<&VenueCalendar> {
        match self {
            Hours::Always => None,
            Hours::Sessions(cal, _) => Some(cal),
        }
    }

    /// Whether the venue traded at any time in the tier bucket starting at `start`.
    fn open(&self, tier: BarTier, start: DateTime<Utc>) -> bool {
        let Hours::Sessions(cal, windows) = self else { return true };
        match tier {
            BarTier::D1 => trading_day(cal, start.date_naive()),
            _ => {
                let end = start + tier_size(tier).span();
                let i = windows.partition_point(|w| w.1 <= start);
                windows.get(i).is_some_and(|w| w.0 < end)
            }
        }
    }

    /// When the tier bucket starting at `start` is over (a 1d bucket: its session's close).
    fn bucket_end(&self, tier: BarTier, start: DateTime<Utc>) -> DateTime<Utc> {
        match tier {
            BarTier::D1 => session_close_instant(self.calendar(), start.date_naive()),
            _ => start + tier_size(tier).span(),
        }
    }
}

/// The missing runs of tier buckets in `[from, to)` (tier-aligned): buckets with
/// no stored bar, no covering fetch, that the venue was open for and that are
/// over by `now`. Closed buckets between missing ones join one run, so a week
/// of minutes is one request per source chunk, not one per session.
fn gaps(
    tier: BarTier,
    hours: &Hours,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    have: &HashSet<DateTime<Utc>>,
    covered: &[(DateTime<Utc>, DateTime<Utc>)],
    now: DateTime<Utc>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let step = tier_size(tier).span();
    let mut out = Vec::new();
    let mut run: Option<(DateTime<Utc>, DateTime<Utc>)> = None;
    let mut t = from;
    while t < to && hours.bucket_end(tier, t) <= now {
        let filled = have.contains(&t) || covered.iter().any(|(a, b)| *a <= t && t < *b);
        if filled {
            out.extend(run.take());
        } else if hours.open(tier, t) {
            let start = run.map_or(t, |r| r.0);
            run = Some((start, t + step));
        }
        t += step;
    }
    out.extend(run);
    out
}

/// The tier buckets of `stored` that count as filled for gap detection: venue
/// bars, and built bars still inside the settle window. A settled built bar
/// (made from the live trade stream) is asked of the venue once; the recorded
/// fetch then stops repeats, and a venue bar replaces the built one.
fn filled(tier: BarTier, hours: &Hours, stored: &[Bar], now: DateTime<Utc>) -> HashSet<DateTime<Utc>> {
    stored
        .iter()
        .filter(|b| b.origin == BarOrigin::Venue || hours.bucket_end(tier, b.open_time) + settle(tier) > now)
        .map(|b| b.open_time)
        .collect()
}

/// The products to ask for `tier` history of `venue`, best first: in the
/// venue's order, enabled and of the venue's own market, declaring the tier,
/// with a registered source, and not known to be unentitled (no data or
/// another market's); an unknown entitlement is allowed.
async fn usable_products(state: &AppState, venue: &str, tier: BarTier) -> Result<Vec<(String, Arc<dyn BarSource>)>, sqlx::Error> {
    let policy = state.venue_policy().current();
    let catalog = products();
    let mut out = Vec::new();
    let mut entitlements = None;
    for (code, _) in policy.order(venue) {
        if policy.rank(venue, &code).is_none() || !catalog.iter().any(|p| p.code == code && p.bars.contains(&tier)) {
            continue;
        }
        let Some(source) = state.bar_sources().get(&code) else { continue };
        if entitlements.is_none() {
            entitlements = Some(crate::data_plans::entitlements(state.pool()).await?);
        }
        let level = entitlements.as_ref().and_then(|e| e.get(&(code.clone(), venue.to_string()))).map(|e| e.level);
        if crate::data_plans::unentitled(level) {
            continue;
        }
        out.push((code, source));
    }
    Ok(out)
}

/// Forget which ranges were fetched for `venue`'s listings, so the next view
/// asks the venue's products again (a product newly enabled or moved up gets
/// asked for what an earlier one found empty). Stored bars stay.
pub(crate) async fn forget_coverage(conn: &mut sqlx::PgConnection, venue: &str) -> Result<u64, sqlx::Error> {
    let done = sqlx::query("DELETE FROM market_bar_fetch WHERE instrument_id IN (SELECT id FROM instrument WHERE venue = $1)")
        .bind(venue)
        .execute(conn)
        .await?;
    Ok(done.rows_affected())
}

pub(crate) async fn instrument(pool: &PgPool, id: i64) -> Result<Option<InstrumentRef>, sqlx::Error> {
    let row = sqlx::query_as::<_, (i64, String, Option<String>, Option<String>, Option<String>)>(
        "SELECT id, symbol, instrument_class, asset_class, venue FROM instrument WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, symbol, instrument_class, asset_class, venue)| InstrumentRef { id, symbol, instrument_class, asset_class, venue }))
}

/// What is known about `[from, to)` of one tier: stored open times and fetched ranges.
async fn known(
    pool: &PgPool,
    id: i64,
    tier: BarTier,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<(Vec<Bar>, Vec<(DateTime<Utc>, DateTime<Utc>)>), sqlx::Error> {
    let stored = bar_store::range(pool, id, tier, from, to).await?;
    let covered = sqlx::query_as(
        "SELECT range_from, range_to FROM market_bar_fetch \
         WHERE instrument_id = $1 AND tier = $2 AND range_to > $3 AND range_from < $4",
    )
    .bind(id)
    .bind(tier.as_str())
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    Ok((stored, covered))
}

/// Fill one gap, once for every concurrent caller: they all get the first
/// caller's outcome. `Ok(false)` = no source had bars and one failed.
async fn fill_gap(
    state: &AppState,
    inst: &InstrumentRef,
    tier: BarTier,
    hours: &Hours<'_>,
    sources: &[(String, Arc<dyn BarSource>)],
    gap: (DateTime<Utc>, DateTime<Utc>),
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let hold = state.bar_fetches().hold((inst.id, tier, gap.0, gap.1));
    let outcome = hold
        .cell
        .get_or_init(|| async { fetch_gap(state.pool(), inst, tier, hours, sources, gap, now).await.map_err(|e| e.to_string()) })
        .await
        .clone();
    outcome.map_err(sqlx::Error::Protocol)
}

/// Ask each product in turn, falling through on an error or an empty answer;
/// store the first bars. A product that stopped short (see `FetchError`) is
/// the answer for the part it covered: its bars are stored and the rest is
/// asked again on a later request. Coverage recorded over the answered range:
/// - bars came back: up to the newest bar's bucket; the tail past it only once
///   it has settled (the source may publish it late);
/// - all answered empty, none failed: the whole gap once settled;
/// - a product failed and none had bars or covered a part: nothing (the error may hide bars).
async fn fetch_gap(
    pool: &PgPool,
    inst: &InstrumentRef,
    tier: BarTier,
    hours: &Hours<'_>,
    sources: &[(String, Arc<dyn BarSource>)],
    (from, to): (DateTime<Utc>, DateTime<Utc>),
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    // An earlier fetch of this gap may have filled it.
    let (stored, covered) = known(pool, inst.id, tier, from, to).await?;
    if gaps(tier, hours, from, to, &filled(tier, hours, &stored, now), &covered, now).is_empty() {
        return Ok(true);
    }
    let step = tier_size(tier).span();
    let (mut failed, mut empty_by, mut answer) = (false, None, None);
    for (code, source) in sources {
        let (bars, range) = match source.bars(inst, tier, from, to).await {
            Ok(bars) => (bars, (from, to)),
            Err(e) => {
                warn!(product = %code, instrument_id = inst.id, tier = tier.as_str(), error = %e, "bar history fetch failed");
                failed = true;
                match e.covered {
                    Some((a, b)) if a.max(from) < b.min(to) => (e.partial, (a.max(from), b.min(to))),
                    _ => continue,
                }
            }
        };
        let bars: Vec<Bar> = bars.into_iter().filter(|b| b.open_time >= from && b.open_time < to).collect();
        let newest = bars.iter().map(|b| b.open_time).max();
        if newest.is_none() && range == (from, to) {
            empty_by.get_or_insert(code.clone());
            continue;
        }
        bar_store::upsert(pool, inst.id, tier, &bars).await?;
        answer = Some((code.clone(), range, newest));
        break;
    }
    let partial = answer.as_ref().is_some_and(|(_, r, _)| *r != (from, to));
    let (product, (a, b), newest) = match (answer, empty_by) {
        (Some(x), _) => x,
        (None, Some(code)) => (code, (from, to), None),
        (None, None) => return Ok(!failed),
    };
    let settled = hours.bucket_end(tier, b - step) + settle(tier) <= now;
    // An empty stretch counts once settled, unless a failure may hide bars in it.
    let covered_to = if settled && (newest.is_some() || partial || !failed) { Some(b) } else { newest.map(|n| (n + step).min(b)) };
    if let Some(covered_to) = covered_to.filter(|t| *t > a) {
        sqlx::query("INSERT INTO market_bar_fetch (instrument_id, tier, range_from, range_to, product) VALUES ($1, $2, $3, $4, $5)")
            .bind(inst.id)
            .bind(tier.as_str())
            .bind(a)
            .bind(covered_to)
            .bind(product)
            .execute(pool)
            .await?;
    }
    Ok(newest.is_some() || !failed)
}

/// Where `limit` bars of `size` ending before `to` start: walks back over the
/// tier buckets the venue calendar says were open (closed periods do not
/// count) until `limit` distinct `size` buckets are covered, but no further
/// than the tier's [`lookback`].
pub async fn range_start(state: &AppState, instrument_id: i64, size: BarSize, to: DateTime<Utc>, limit: usize) -> Result<DateTime<Utc>, BarsError> {
    let pool = state.pool();
    let inst = instrument(pool, instrument_id).await?.ok_or(BarsError::UnknownInstrument)?;
    let tier = size.tier();
    let end = bucket_key(size, to);
    let floor = end - lookback(tier);
    let calendars = state.calendars().get(pool).await.map_err(BarsError::Calendars)?;
    let hours = Hours::new(inst.venue.as_deref().and_then(|v| calendars.get(v)), floor, end);
    Ok(walk_back(tier, size, &hours, end, floor, limit))
}

fn walk_back(tier: BarTier, size: BarSize, hours: &Hours, end: DateTime<Utc>, floor: DateTime<Utc>, limit: usize) -> DateTime<Utc> {
    let step = tier_size(tier).span();
    let (mut t, mut count, mut last) = (bucket_key(tier_size(tier), end), 0, None);
    while t - step >= floor {
        t -= step;
        if !hours.open(tier, t) {
            continue;
        }
        let k = bucket_key(size, t);
        if last != Some(k) {
            count += 1;
            last = Some(k);
            if count == limit {
                return k;
            }
        }
    }
    bucket_key(size, floor)
}

/// Bars of `size` for `instrument_id` with open time in `[from, to)` (both cut
/// to `size` buckets), ascending. Missing tier buckets are fetched first from
/// the venue's ranked products; without any usable product the stored bars are
/// returned with `note` = [`NO_HISTORY`].
pub async fn bars(
    state: &AppState,
    instrument_id: i64,
    size: BarSize,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<BarsResult, BarsError> {
    let now = Utc::now();
    let pool = state.pool();
    let inst = instrument(pool, instrument_id).await?.ok_or(BarsError::UnknownInstrument)?;
    let tier = size.tier();
    let (from, to) = (bucket_key(size, from), bucket_key(size, to));
    let sources = match inst.venue.as_deref() {
        Some(venue) => usable_products(state, venue, tier).await?,
        None => Vec::new(),
    };
    let note = sources.is_empty().then(|| NO_HISTORY.to_string());
    let (mut stored, covered) = known(pool, inst.id, tier, from, to).await?;
    if !sources.is_empty() {
        let calendars = state.calendars().get(pool).await.map_err(BarsError::Calendars)?;
        let hours = Hours::new(inst.venue.as_deref().and_then(|v| calendars.get(v)), from, to);
        let missing = gaps(tier, &hours, from, to, &filled(tier, &hours, &stored, now), &covered, now);
        for gap in &missing {
            fill_gap(state, &inst, tier, &hours, &sources, *gap, now).await?;
        }
        if !missing.is_empty() {
            stored = bar_store::range(pool, inst.id, tier, from, to).await?;
        }
    }
    Ok(BarsResult { bars: aggregate(size, &stored), note })
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BarsQuery {
    pub instrument_id: i64,
    /// One of 1m 3m 5m 15m 30m 1h 2h 4h 8h 12h 1D 3D 1W 1M.
    pub size: String,
    /// Unix seconds; bars end at or before it. Default now.
    pub to: Option<i64>,
    /// Number of bars, 1..=1000 (closed venue periods do not count). Default 500.
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BarRow {
    /// Open time, Unix seconds (1D and longer: the session date at 00:00 UTC).
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: Option<f64>,
    /// `venue` or `built`.
    pub origin: String,
    /// The data product that supplied the bar.
    pub product: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BarsResponse {
    pub bars: Vec<BarRow>,
    /// Why there is no history, e.g. "No bar history from this source".
    pub note: Option<String>,
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.into() }
}

/// Chart bars for a listing
///
/// The newest `limit` bars of `size` that end before `to`, ascending. Missing
/// history is fetched first from the venue's data products in Data feeds order.
#[utoipa::path(
    get, path = "/market/bars", tag = "market",
    params(BarsQuery),
    responses(
        (status = 200, description = "Bars, oldest first", body = BarsResponse),
        (status = 400, description = "Unknown size or limit out of range"),
        (status = 404, description = "Unknown instrument"),
        (status = 503, description = "Venue calendars unavailable"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_bars(State(state): State<AppState>, Query(q): Query<BarsQuery>) -> Result<Json<BarsResponse>, ApiError> {
    let size = BarSize::parse(&q.size).ok_or_else(|| bad_request(format!("unknown bar size {}", q.size)))?;
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(bad_request(format!("limit must be 1..={MAX_LIMIT}")));
    }
    let to = match q.to {
        Some(s) => Utc.timestamp_opt(s, 0).single().ok_or_else(|| bad_request("to out of range"))?,
        None => Utc::now(),
    };
    let api = |e| match e {
        BarsError::UnknownInstrument => ApiError { status: StatusCode::NOT_FOUND, message: "unknown instrument".into() },
        BarsError::Calendars(e) => crate::handlers::pricing_error(e),
        BarsError::Db(e) => crate::handlers::internal("failed to load bars", e),
    };
    let from = range_start(&state, q.instrument_id, size, to, limit).await.map_err(api)?;
    let got = bars(&state, q.instrument_id, size, from, to).await.map_err(api)?;
    let skip = got.bars.len().saturating_sub(limit);
    let bars = got
        .bars
        .into_iter()
        .skip(skip)
        .map(|b| BarRow {
            t: b.open_time.timestamp(),
            o: b.open,
            h: b.high,
            l: b.low,
            c: b.close,
            v: b.volume,
            origin: b.origin.as_str().to_string(),
            product: b.product,
        })
        .collect();
    Ok(Json(BarsResponse { bars, note: got.note }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::venue_calendar::VenueCalendar;
    use crate::venue_sources::VenuePolicy;
    use async_trait::async_trait;
    use chrono::{Duration, NaiveTime};
    use dataprovider::InstrumentRef;
    use gateway::md::bars::{BarOrigin, BarSource};
    use sqlx::PgPool;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    static DB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

    async fn instrument(pool: &PgPool) -> i64 {
        let symbol = format!("H{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNYS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn drop_instrument(pool: &PgPool, id: i64) {
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(pool).await.unwrap();
    }

    #[derive(Clone, Copy)]
    enum Answer {
        Bars,
        /// Bars only for buckets that opened more than this long ago.
        Lagging(Duration),
        Empty,
        Fail,
        /// Stops short: bars and coverage for the newer half only.
        Partial,
    }

    /// A bar source that counts its calls and answers every tier bucket in the
    /// asked range (`Bars`), nothing (`Empty`) or an error (`Fail`).
    struct Fake {
        product: &'static str,
        answer: Answer,
        delay: std::time::Duration,
        calls: AtomicUsize,
        asked: Mutex<Vec<(BarTier, DateTime<Utc>, DateTime<Utc>)>>,
    }

    impl Fake {
        fn new(product: &'static str, answer: Answer) -> Arc<Fake> {
            Arc::new(Fake { product, answer, delay: std::time::Duration::ZERO, calls: AtomicUsize::new(0), asked: Mutex::default() })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl BarSource for Fake {
        fn product(&self) -> &'static str {
            self.product
        }
        async fn bars(&self, _: &InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, gateway::md::bars::FetchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.asked.lock().unwrap().push((tier, from, to));
            tokio::time::sleep(self.delay).await;
            let step = match tier {
                BarTier::M1 => Duration::minutes(1),
                BarTier::H1 => Duration::hours(1),
                BarTier::D1 => Duration::days(1),
            };
            let mid = from + (to - from) / 2;
            let from = if matches!(self.answer, Answer::Partial) { mid } else { from };
            match self.answer {
                Answer::Fail => Err("down".into()),
                Answer::Empty => Ok(vec![]),
                Answer::Bars | Answer::Lagging(_) | Answer::Partial => {
                    let to = match self.answer {
                        Answer::Lagging(lag) => to.min(Utc::now() - lag),
                        _ => to,
                    };
                    let mut out = vec![];
                    let mut t = from;
                    let mut i = 0.0;
                    while t < to {
                        out.push(Bar {
                            open_time: t,
                            open: 100.0 + i,
                            high: 101.0 + i,
                            low: 99.0 + i,
                            close: 100.5 + i,
                            volume: Some(1.0),
                            origin: BarOrigin::Venue,
                            product: self.product.into(),
                        });
                        t += step;
                        i += 1.0;
                    }
                    if matches!(self.answer, Answer::Partial) {
                        return Err(gateway::md::bars::FetchError::partial("pacing", out, Some((mid, to))));
                    }
                    Ok(out)
                }
            }
        }
    }

    fn state(pool: &PgPool, policy: &[(&str, &str, i32, bool)], sources: &[Arc<Fake>], cals: HashMap<String, VenueCalendar>) -> AppState {
        let state = crate::handlers::tests::test_app_state(pool.clone());
        state.venue_policy().set(VenuePolicy::from_rows(policy));
        for s in sources {
            state.bar_sources().set(s.clone());
        }
        state.calendars().set_for_test(cals);
        state
    }

    fn xnys() -> HashMap<String, VenueCalendar> {
        HashMap::from([(
            "XNYS".to_string(),
            VenueCalendar {
                tz: chrono_tz::America::New_York,
                open: NaiveTime::from_hms_opt(9, 30, 0),
                close: NaiveTime::from_hms_opt(16, 0, 0),
                holidays: Default::default(),
                closed: false,
            },
        )])
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    // Tuesday 2026-11-10, 15:00-16:00 UTC: inside the XNYS session.
    fn hour() -> (DateTime<Utc>, DateTime<Utc>) {
        (at("2026-11-10T15:00:00Z"), at("2026-11-10T16:00:00Z"))
    }

    const BOTH: &[(&str, &str, i32, bool)] = &[("XNYS", "IBKR_TWS", 0, true), ("XNYS", "DATABENTO", 1, true)];

    #[test]
    fn closed_buckets_join_one_run_and_stored_ones_split_it() {
        let cals = xnys();
        let (from, to) = (at("2026-11-09T00:00:00Z"), at("2026-11-12T00:00:00Z"));
        let hours = Hours::new(cals.get("XNYS"), from, to);
        let now = at("2026-12-01T00:00:00Z");
        // three sessions Mon-Wed: one run from Monday's first open hour to Wednesday's last
        let all = gaps(BarTier::H1, &hours, from, to, &HashSet::new(), &[], now);
        assert_eq!(all, vec![(at("2026-11-09T14:00:00Z"), at("2026-11-11T21:00:00Z"))]);
        // a stored Tuesday hour and a fetched Wednesday split it
        let have = HashSet::from([at("2026-11-10T15:00:00Z")]);
        let covered = [(at("2026-11-11T00:00:00Z"), at("2026-11-12T00:00:00Z"))];
        let split = gaps(BarTier::H1, &hours, from, to, &have, &covered, now);
        assert_eq!(split, vec![(at("2026-11-09T14:00:00Z"), at("2026-11-10T15:00:00Z")), (at("2026-11-10T16:00:00Z"), at("2026-11-10T21:00:00Z"))]);
        // nothing past now: the open bucket and later are never gaps
        let early = gaps(BarTier::H1, &hours, from, to, &HashSet::new(), &[], at("2026-11-09T16:30:00Z"));
        assert_eq!(early, vec![(at("2026-11-09T14:00:00Z"), at("2026-11-09T16:00:00Z"))]);
        // daily: weekend dates are not gaps
        let days = gaps(BarTier::D1, &Hours::new(cals.get("XNYS"), at("2026-11-13T00:00:00Z"), at("2026-11-17T00:00:00Z")), at("2026-11-13T00:00:00Z"), at("2026-11-17T00:00:00Z"), &HashSet::new(), &[], now);
        assert_eq!(days, vec![(at("2026-11-13T00:00:00Z"), at("2026-11-17T00:00:00Z"))]);
        let fri_only = gaps(BarTier::D1, &Hours::new(cals.get("XNYS"), at("2026-11-13T00:00:00Z"), at("2026-11-16T00:00:00Z")), at("2026-11-13T00:00:00Z"), at("2026-11-16T00:00:00Z"), &HashSet::new(), &[], now);
        assert_eq!(fri_only, vec![(at("2026-11-13T00:00:00Z"), at("2026-11-14T00:00:00Z"))]);
    }

    fn query(size: &str, to: Option<i64>, limit: Option<usize>, id: i64) -> Query<BarsQuery> {
        Query(BarsQuery { instrument_id: id, size: size.into(), to, limit })
    }

    #[tokio::test]
    async fn bad_size_and_limit_are_rejected() {
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/oms_test_never_connects").unwrap();
        let st = crate::handlers::tests::test_app_state(pool);
        for q in [query("2m", None, None, 1), query("1m", None, Some(0), 1), query("1m", None, Some(1001), 1)] {
            let e = get_bars(State(st.clone()), q).await.unwrap_err();
            assert_eq!(e.status, StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn route_returns_newest_limit_bars_before_to() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        // to mid-bucket: the 15:45 bar is still open at 15:50, so it is left out
        let to = at("2026-11-10T15:50:00Z").timestamp();
        let Json(got) = get_bars(State(st.clone()), query("15m", Some(to), Some(2), id)).await.unwrap();
        let ts: Vec<i64> = got.bars.iter().map(|b| b.t).collect();
        assert_eq!(ts, vec![at("2026-11-10T15:15:00Z").timestamp(), at("2026-11-10T15:30:00Z").timestamp()]);
        assert_eq!((got.bars[0].origin.as_str(), got.bars[0].product.as_str(), got.note), ("venue", "IBKR_TWS", None));
        let e = get_bars(State(st), query("1m", None, None, -1)).await.unwrap_err();
        assert_eq!(e.status, StatusCode::NOT_FOUND);
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn stored_range_is_not_refetched() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let (from, to) = hour();
        let first = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(first.bars.len(), 60);
        assert_eq!(first.note, None);
        assert_eq!(ib.calls(), 1);
        let again = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(again.bars, first.bars);
        assert_eq!(ib.calls(), 1, "stored range is served from the store");
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn gap_falls_through_to_next_product() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Fail);
        let db = Fake::new("DATABENTO", Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone(), db.clone()], xnys());
        let (from, to) = hour();
        let got = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!((ib.calls(), db.calls()), (1, 1));
        assert_eq!(got.bars.len(), 60);
        let stored = crate::bar_store::range(&pool, id, BarTier::M1, from, to).await.unwrap();
        assert_eq!(stored.len(), 60);
        assert!(stored.iter().all(|b| b.product == "DATABENTO"));
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn disabled_or_other_market_product_is_skipped() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let conn = format!("BARS-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        // its own broker code: (broker_code, environment) is unique
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $1, 'PAPER', 'ACTIVE')")
            .bind(&conn)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO connection_entitlement (connection_code, product, venue, level, source, reason, checked_at) \
             VALUES ($1, 'DATABENTO', 'XNYS', 'other_market', 'observed', 'test', now())",
        )
        .bind(&conn)
        .execute(&pool)
        .await
        .unwrap();
        let ib = Fake::new("IBKR_TWS", Answer::Bars);
        let db = Fake::new("DATABENTO", Answer::Bars);
        let bn = Fake::new("BINANCE", Answer::Bars);
        let policy = &[("XNYS", "IBKR_TWS", 0, false), ("XNYS", "DATABENTO", 1, true), ("XNYS", "BINANCE", 2, true)];
        let st = state(&pool, policy, &[ib.clone(), db.clone(), bn.clone()], xnys());
        let (from, to) = hour();
        let got = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!((ib.calls(), db.calls(), bn.calls()), (0, 0, 1), "disabled and other-market skipped; unknown allowed");
        assert!(got.bars.iter().all(|b| b.product == "BINANCE") && got.bars.len() == 60);
        sqlx::query("DELETE FROM broker_connection WHERE code = $1").bind(&conn).execute(&pool).await.unwrap();
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn no_product_with_history_returns_empty_with_reason() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        // ALPACA declares no history (and prices another market); IBKR has no source registered.
        let st = state(&pool, &[("XNYS", "ALPACA", 0, true), ("XNYS", "IBKR_TWS", 1, true)], &[], xnys());
        let (from, to) = hour();
        let got = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert!(got.bars.is_empty());
        assert_eq!(got.note.as_deref(), Some(NO_HISTORY));
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn concurrent_requests_share_one_fetch() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let slow = |answer| {
            Arc::new(Fake {
                product: "IBKR_TWS",
                answer,
                delay: std::time::Duration::from_millis(300),
                calls: AtomicUsize::new(0),
                asked: Mutex::default(),
            })
        };
        let (from, to) = hour();
        let id = instrument(&pool).await;
        let ib = slow(Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let (a, b) = tokio::join!(bars(&st, id, BarSize::M1, from, to), bars(&st, id, BarSize::M1, from, to));
        assert_eq!(ib.calls(), 1);
        assert_eq!(a.unwrap().bars.len(), 60);
        assert_eq!(b.unwrap().bars.len(), 60);
        assert!(st.bar_fetches().0.lock().unwrap().is_empty(), "entries released");
        drop_instrument(&pool, id).await;
        // a failing source: the waiter gets the leader's outcome, not a second call
        let id = instrument(&pool).await;
        let down = slow(Answer::Fail);
        let st = state(&pool, BOTH, &[down.clone()], xnys());
        let (a, b) = tokio::join!(bars(&st, id, BarSize::M1, from, to), bars(&st, id, BarSize::M1, from, to));
        assert_eq!(down.calls(), 1);
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.bars.is_empty() && b.bars.is_empty());
        assert_eq!((a.note, b.note), (None, None));
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn lagging_tail_is_fetched_again() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let lag = Fake::new("IBKR_TWS", Answer::Lagging(Duration::minutes(30)));
        let st = state(&pool, BOTH, &[lag.clone()], HashMap::new());
        let now = Utc::now();
        let from = gateway::md::bars::bucket_start(BarSize::M1, now - Duration::hours(3));
        bars(&st, id, BarSize::M1, from, now).await.unwrap();
        let newest = crate::bar_store::range(&pool, id, BarTier::M1, from, now).await.unwrap().last().unwrap().open_time;
        let recorded: Vec<(DateTime<Utc>, DateTime<Utc>)> =
            sqlx::query_as("SELECT range_from, range_to FROM market_bar_fetch WHERE instrument_id = $1").bind(id).fetch_all(&pool).await.unwrap();
        assert_eq!(recorded, vec![(from, newest + Duration::minutes(1))], "covered only up to the newest bar");
        bars(&st, id, BarSize::M1, from, Utc::now()).await.unwrap();
        let asked = lag.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[1].1, newest + Duration::minutes(1), "the unsettled tail is asked again");
        // an old partial answer is settled: the whole gap is covered
        let old = Fake::new("IBKR_TWS", Answer::Lagging(Duration::minutes(30)));
        let id2 = instrument(&pool).await;
        let st = state(&pool, BOTH, &[old.clone()], HashMap::new());
        let (f, t) = (now - Duration::hours(3), now - Duration::minutes(70));
        let (f, t) = (gateway::md::bars::bucket_start(BarSize::M1, f), gateway::md::bars::bucket_start(BarSize::M1, t));
        bars(&st, id2, BarSize::M1, f, t).await.unwrap();
        bars(&st, id2, BarSize::M1, f, t).await.unwrap();
        assert_eq!(old.calls(), 1);
        drop_instrument(&pool, id).await;
        drop_instrument(&pool, id2).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn limit_counts_open_buckets() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let st = state(&pool, BOTH, &[], xnys());
        // Monday 14:40Z: 10 minutes of Monday, Friday's 390, then 100 of Thursday
        let to = at("2026-11-16T14:40:00Z");
        assert_eq!(range_start(&st, id, BarSize::M1, to, 500).await.unwrap(), at("2026-11-12T19:20:00Z"));
        assert_eq!(range_start(&st, id, BarSize::M1, to, 15).await.unwrap(), at("2026-11-13T20:55:00Z"));
        // 15m: Monday's 14:30 bucket is still open at `to`; Friday's from 20:45 back
        assert_eq!(range_start(&st, id, BarSize::M15, to, 3).await.unwrap(), at("2026-11-13T20:15:00Z"));
        // daily: the weekend does not count
        assert_eq!(range_start(&st, id, BarSize::D1, to, 2).await.unwrap(), at("2026-11-12T00:00:00Z"));
        // capped at the tier lookback on a 24/7 listing
        let open = state(&pool, BOTH, &[], HashMap::new());
        assert_eq!(range_start(&open, id, BarSize::M1, to, 1000).await.unwrap(), to - Duration::minutes(1000));
        assert_eq!(range_start(&open, id, BarSize::D1, to, 1000).await.unwrap(), at("2026-11-16T00:00:00Z") - Duration::days(1000));
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn derived_sizes_aggregate_from_tier() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let (from, to) = hour();
        let got = bars(&st, id, BarSize::M15, from, to).await.unwrap();
        assert_eq!(ib.asked.lock().unwrap().as_slice(), &[(BarTier::M1, from, to)]);
        assert_eq!(got.bars.len(), 4);
        let b = &got.bars[1];
        assert_eq!(b.open_time, at("2026-11-10T15:15:00Z"));
        // minutes 15..29: open of 15, high of 29, low of 15, close of 29, volume 15
        assert_eq!((b.open, b.high, b.low, b.close, b.volume), (115.0, 130.0, 114.0, 129.5, Some(15.0)));
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn closed_session_is_not_a_gap() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        // Saturday and Sunday, 2026-11-14/15
        for size in [BarSize::M1, BarSize::H1, BarSize::D1] {
            let got = bars(&st, id, size, at("2026-11-14T00:00:00Z"), at("2026-11-16T00:00:00Z")).await.unwrap();
            assert!(got.bars.is_empty());
            assert_eq!(got.note, None);
        }
        // Tuesday after the close (21:00-23:00 UTC = 16:00-18:00 New York)
        bars(&st, id, BarSize::M1, at("2026-11-10T21:00:00Z"), at("2026-11-10T23:00:00Z")).await.unwrap();
        assert_eq!(ib.calls(), 0);
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn empty_fetch_is_not_repeated() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Empty);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let (from, to) = hour();
        let got = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert!(got.bars.is_empty());
        assert_eq!(got.note, None);
        assert_eq!(ib.calls(), 1);
        bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(ib.calls(), 1, "an empty answer is recorded and not asked again");
        drop_instrument(&pool, id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn failed_fetch_is_retried_and_open_bucket_never_fetched() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Fail);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let (from, to) = hour();
        bars(&st, id, BarSize::M1, from, to).await.unwrap();
        bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(ib.calls(), 2, "an error is not recorded as coverage");
        // a 24/7 listing up to an hour from now: asked only up to the current minute
        let open = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[open.clone()], HashMap::new());
        let now = Utc::now();
        bars(&st, id, BarSize::M1, now - Duration::minutes(10), now + Duration::hours(1)).await.unwrap();
        let asked = open.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].2 <= gateway::md::bars::bucket_start(BarSize::M1, Utc::now()));
        drop_instrument(&pool, id).await;
    }

    /// A source that stops short: its newer bars are kept and covered, the
    /// older part is asked again next time (and only that part).
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn partial_answer_keeps_bars_and_asks_the_rest_again() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let ib = Fake::new("IBKR_TWS", Answer::Partial);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let (from, to) = hour();
        let mid = from + Duration::minutes(30);
        let got = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(got.bars.len(), 30);
        assert_eq!(got.bars[0].open_time, mid);
        let recorded: Vec<(DateTime<Utc>, DateTime<Utc>)> =
            sqlx::query_as("SELECT range_from, range_to FROM market_bar_fetch WHERE instrument_id = $1").bind(id).fetch_all(&pool).await.unwrap();
        assert_eq!(recorded, vec![(mid, to)]);
        bars(&st, id, BarSize::M1, from, to).await.unwrap();
        let asked = ib.asked.lock().unwrap().clone();
        assert_eq!(asked, vec![(BarTier::M1, from, to), (BarTier::M1, from, mid)], "only the unanswered part is asked again");
        drop_instrument(&pool, id).await;
    }

    /// Settled minutes built from the trade stream are asked of the venue
    /// once and replaced by its bars; recent built minutes are left alone.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn settled_built_minutes_are_replaced_by_venue_bars_once() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let built = |t: DateTime<Utc>| Bar { open_time: t, open: 1.0, high: 1.0, low: 1.0, close: 1.0, volume: Some(1.0), origin: BarOrigin::Built, product: "IBKR_TWS".into() };
        let (from, to) = hour();
        let old: Vec<Bar> = (0..60).map(|m| built(from + Duration::minutes(m))).collect();
        crate::bar_store::upsert(&pool, id, BarTier::M1, &old).await.unwrap();
        let ib = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[ib.clone()], xnys());
        let got = bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(ib.calls(), 1);
        assert!(got.bars.iter().all(|b| b.origin == BarOrigin::Venue) && got.bars.len() == 60);
        bars(&st, id, BarSize::M1, from, to).await.unwrap();
        assert_eq!(ib.calls(), 1, "asked once");
        // A built minute inside the settle window (a 24/7 listing, 20 minutes ago) is not asked for.
        let id2 = instrument(&pool).await;
        let recent = gateway::md::bars::bucket_start(BarSize::M1, Utc::now() - Duration::minutes(20));
        crate::bar_store::upsert(&pool, id2, BarTier::M1, &[built(recent)]).await.unwrap();
        let fresh = Fake::new("IBKR_TWS", Answer::Bars);
        let st = state(&pool, BOTH, &[fresh.clone()], HashMap::new());
        bars(&st, id2, BarSize::M1, recent, recent + Duration::minutes(1)).await.unwrap();
        assert_eq!(fresh.calls(), 0);
        drop_instrument(&pool, id).await;
        drop_instrument(&pool, id2).await;
    }
}
