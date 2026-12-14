//! The option IV sweep: implied volatilities across every expiry of an
//! underlying's options, for the term structure and the volatility surface.
//!
//! The chain's live quotes cover only the strikes near the money of the expiry
//! on screen. A sweep, started by a user (`POST …/options/surface/sweep`), walks
//! every listed expiry instead: for each it takes the strikes nearest 80, 85, …
//! 120 % of the underlying's price ([`MONEYNESS`]: the put below it, the call
//! above it, both at the money), asks for their quotes [`BATCH`] contracts at a time as owner
//! `sweep:<underlying>:<venue>` at [`Priority::Sweep`], solves each IV from the
//! mid (else the last) with the chain's model, and stores it in
//! `option_iv_point`. The lowest priority means a feed with a line cap (IBKR)
//! only gives the sweep lines nobody else wants, and takes them back first.
//!
//! One sweep runs at a time; others queue. Points stay in this database only
//! (market data licences) and are deleted after [`KEEP_DAYS`] days.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, NaiveDate, Utc};
use dataprovider::Priority;
use gateway::md::MdHandle;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app_state::AppState;
use crate::handlers::ApiError;
use crate::instruments_api::ChainRow;
use crate::marks::{Mark, MarkStore};
use crate::market_stream::{contract_terms, model_quote, spot_of, Terms};

/// Contracts priced at once: one line each, plus one for the underlying.
pub const BATCH: usize = 24;
/// The strikes a sweep prices on each expiry, as a share of the underlying's
/// price: the volatility surface's columns.
pub const MONEYNESS: [f64; 9] = [0.8, 0.85, 0.9, 0.95, 1.0, 1.05, 1.1, 1.15, 1.2];
/// Expiries per sweep, the nearest first.
pub const MAX_EXPIRIES: usize = 16;
/// How long a batch waits for its quotes.
const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(250);
/// The pause between batches, so a venue's pacing limits are never pressed.
const PAUSE: Duration = Duration::from_secs(1);
/// A mark older than the sweep's start by more than this is not used.
const FRESH: chrono::Duration = chrono::Duration::seconds(60);
pub const KEEP_DAYS: i32 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SweepState {
    Queued,
    Running,
    Done,
    Failed,
}

/// The last sweep of one underlying on one venue, since the OMS started.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct SweepStatus {
    pub state: SweepState,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Expiries whose contracts have all been asked for, of `expiries`.
    pub expiries_done: usize,
    pub expiries: usize,
    /// IVs stored.
    pub points: usize,
    /// Contracts asked for that got no usable price (no quote in time, no line, or no IV solves).
    pub unpriced: usize,
    pub error: Option<String>,
}

impl SweepStatus {
    fn queued(now: DateTime<Utc>) -> Self {
        Self { state: SweepState::Queued, started_at: now, finished_at: None, expiries_done: 0, expiries: 0, points: 0, unpriced: 0, error: None }
    }
    fn active(&self) -> bool {
        matches!(self.state, SweepState::Queued | SweepState::Running)
    }
}

/// What a sweep needs from the running OMS.
#[derive(Clone)]
pub struct Deps {
    pub pool: PgPool,
    pub md: MdHandle,
    pub marks: MarkStore,
    pub rate: f64,
}

impl Deps {
    pub fn of(state: &AppState) -> Self {
        Self {
            pool: state.pool().clone(),
            md: state.market_data().handle(),
            marks: state.marks().clone(),
            rate: crate::config::risk_free_rate(),
        }
    }
}

type Key = (i64, String);

/// The sweeps' status, and the turn that lets one run at a time.
#[derive(Clone, Default)]
pub struct Sweeps {
    status: Arc<Mutex<HashMap<Key, SweepStatus>>>,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl Sweeps {
    pub fn status(&self, underlying_id: i64, venue: &str) -> Option<SweepStatus> {
        self.status.lock().unwrap().get(&(underlying_id, venue.to_string())).cloned()
    }

    fn update(&self, key: &Key, f: impl FnOnce(&mut SweepStatus)) {
        if let Some(s) = self.status.lock().unwrap().get_mut(key) {
            f(s);
        }
    }

    /// Start a sweep of `underlying_id`'s options on `venue`, unless one is
    /// already queued or running for them. Returns its status.
    pub fn start(&self, deps: Deps, underlying_id: i64, venue: &str) -> SweepStatus {
        let key = (underlying_id, venue.to_string());
        {
            let mut all = self.status.lock().unwrap();
            if let Some(s) = all.get(&key).filter(|s| s.active()) {
                return s.clone();
            }
            all.insert(key.clone(), SweepStatus::queued(Utc::now()));
        }
        let sweeps = self.clone();
        tokio::spawn(async move {
            let _turn = sweeps.turn.lock().await;
            sweeps.update(&key, |s| {
                s.state = SweepState::Running;
                s.started_at = Utc::now();
            });
            let result = sweep(&deps, &sweeps, &key).await;
            sweeps.update(&key, |s| {
                s.finished_at = Some(Utc::now());
                match result {
                    Ok(()) => s.state = SweepState::Done,
                    Err(e) => {
                        tracing::warn!(underlying_id = key.0, venue = %key.1, error = %e, "option IV sweep failed");
                        s.state = SweepState::Failed;
                        s.error = Some(e);
                    }
                }
            });
        });
        self.status(underlying_id, venue).expect("just inserted")
    }
}

/// The contracts a sweep prices on one expiry: for each of `moneyness` (strike
/// as a share of `spot`), the listed strike nearest it, by its out-of-the-money
/// side (the put below the spot, the call above it); both sides of the strike
/// nearest the spot. A strike that lists only the other side uses that one.
pub fn pick_contracts(rows: &[ChainRow], spot: f64, moneyness: &[f64]) -> Vec<i64> {
    let listed: Vec<&ChainRow> = rows.iter().filter(|r| r.call.is_some() || r.put.is_some()).collect();
    let nearest = |k: f64| listed.iter().min_by(|a, b| (a.strike - k).abs().total_cmp(&(b.strike - k).abs())).copied();
    let Some(atm) = nearest(spot).map(|r| r.strike) else { return Vec::new() };
    let mut near: Vec<&ChainRow> = moneyness.iter().filter_map(|m| nearest(m * spot)).chain(nearest(spot)).collect();
    near.sort_by(|a, b| a.strike.total_cmp(&b.strike));
    near.dedup_by(|a, b| a.strike == b.strike);
    let id = |leg: &Option<crate::instruments_api::ChainLeg>| leg.as_ref().map(|l| l.instrument_id);
    near.into_iter()
        .flat_map(|r| {
            let (call, put) = (id(&r.call), id(&r.put));
            if r.strike == atm {
                vec![put, call]
            } else if r.strike < spot {
                vec![put.or(call)]
            } else {
                vec![call.or(put)]
            }
        })
        .flatten()
        .collect()
}

/// A mark the sweep may use: priced (two-sided or a last) and not older than the sweep.
fn usable(mark: Option<Mark>, since: DateTime<Utc>) -> Option<Mark> {
    mark.filter(|m| m.ts >= since - FRESH && (m.is_two_sided() || m.last.is_some()))
}

/// Drops the sweep's lines however the sweep ends.
struct Lines<'a> {
    md: &'a MdHandle,
    owner: String,
}

impl Drop for Lines<'_> {
    fn drop(&mut self) {
        self.md.unsubscribe_owner(&self.owner);
    }
}

/// The active expiries the venue lists on the underlying that have not expired, nearest first.
async fn expiries(pool: &PgPool, underlying_id: i64, venue: &str) -> sqlx::Result<Vec<NaiveDate>> {
    sqlx::query_scalar(
        "SELECT d.expiry_date FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
          WHERE d.underlying_id = $1 AND i.venue = $2 AND i.instrument_class = 'OPTION' AND i.status = 'ACTIVE' \
            AND d.expiry_date IS NOT NULL \
            AND COALESCE(d.expires_at, (d.expiry_date + time '16:00') AT TIME ZONE 'America/New_York') > now() \
          GROUP BY 1 ORDER BY 1 LIMIT $3",
    )
    .bind(underlying_id)
    .bind(venue)
    .bind(MAX_EXPIRIES as i64)
    .fetch_all(pool)
    .await
}

/// Wait until every id has a usable mark, or [`WAIT`] has passed.
async fn wait_for(marks: &MarkStore, ids: &[i64], since: DateTime<Utc>) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while tokio::time::Instant::now() < deadline {
        if ids.iter().all(|id| usable(marks.get_any(*id), since).is_some()) {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// One stored IV.
struct Point {
    instrument_id: i64,
    expiry: NaiveDate,
    terms: Terms,
    iv: f64,
    from: &'static str,
    spot: f64,
    delayed: bool,
}

async fn store(pool: &PgPool, underlying_id: i64, venue: &str, at: DateTime<Utc>, points: &[Point]) -> sqlx::Result<()> {
    let kind = |p: &Point| if p.terms.kind == risk::options::OptionKind::Call { "CALL" } else { "PUT" };
    sqlx::query(
        "INSERT INTO option_iv_point \
           (instrument_id, observed_at, underlying_id, venue, expiry_date, expires_at, strike, option_kind, iv, price_from, spot, delayed) \
         SELECT id, $2, $3, $4, e, x, k::numeric, o, v, f, s, d \
           FROM UNNEST($1::bigint[], $5::date[], $6::timestamptz[], $7::float8[], $8::text[], $9::float8[], $10::text[], $11::float8[], $12::bool[]) \
                AS t(id, e, x, k, o, v, f, s, d) \
         ON CONFLICT DO NOTHING",
    )
    .bind(points.iter().map(|p| p.instrument_id).collect::<Vec<_>>())
    .bind(at)
    .bind(underlying_id)
    .bind(venue)
    .bind(points.iter().map(|p| p.expiry).collect::<Vec<_>>())
    .bind(points.iter().map(|p| p.terms.expires_at).collect::<Vec<_>>())
    .bind(points.iter().map(|p| p.terms.strike).collect::<Vec<_>>())
    .bind(points.iter().map(kind).collect::<Vec<_>>())
    .bind(points.iter().map(|p| p.iv).collect::<Vec<_>>())
    .bind(points.iter().map(|p| p.from).collect::<Vec<_>>())
    .bind(points.iter().map(|p| p.spot).collect::<Vec<_>>())
    .bind(points.iter().map(|p| p.delayed).collect::<Vec<_>>())
    .execute(pool)
    .await
    .map(|_| ())
}

async fn sweep(deps: &Deps, sweeps: &Sweeps, key: &Key) -> Result<(), String> {
    let (underlying_id, venue) = (key.0, key.1.as_str());
    let db = |e: sqlx::Error| format!("database: {e}");
    let since = Utc::now();
    let lines = Lines { md: &deps.md, owner: format!("sweep:{underlying_id}:{venue}") };
    let Some(underlying) = crate::market_stream::instruments(&deps.pool, vec![underlying_id]).await.pop() else {
        return Err("unknown instrument".into());
    };
    deps.md.subscribe(&lines.owner, Priority::Sweep, vec![underlying.clone()]);
    wait_for(&deps.marks, &[underlying_id], since).await;
    let spot = |marks: &MarkStore| usable(marks.get_any(underlying_id), since).as_ref().and_then(spot_of);
    let Some(start_spot) = spot(&deps.marks) else {
        return Err(format!("no price for {}", underlying.symbol));
    };

    // The contracts of every expiry, in expiry order.
    let dates = expiries(&deps.pool, underlying_id, venue).await.map_err(db)?;
    let mut picked: Vec<(NaiveDate, i64)> = Vec::new();
    for expiry in &dates {
        let rows = crate::derivatives_api::chain_for(&deps.pool, underlying_id, venue, *expiry, None).await.map_err(db)?.unwrap_or_default();
        picked.extend(pick_contracts(&rows, start_spot, &MONEYNESS).into_iter().map(|id| (*expiry, id)));
    }
    let expiries_total = dates.len();
    sweeps.update(key, |s| s.expiries = expiries_total);
    if picked.is_empty() {
        return Err("no listed options to sweep".into());
    }
    let ids: Vec<i64> = picked.iter().map(|(_, id)| *id).collect();
    let terms = contract_terms(&deps.pool, &ids).await;
    let last_of: HashMap<NaiveDate, usize> = picked.iter().enumerate().map(|(i, (e, _))| (*e, i)).collect();

    let mut done = 0;
    for (n, batch) in picked.chunks(BATCH).enumerate() {
        let batch_ids: Vec<i64> = batch.iter().map(|(_, id)| *id).collect();
        let contracts = crate::market_stream::instruments(&deps.pool, batch_ids.clone()).await;
        deps.md.subscribe(&lines.owner, Priority::Sweep, contracts);
        wait_for(&deps.marks, &batch_ids, since).await;

        let now = Utc::now();
        let points: Vec<Point> = match spot(&deps.marks) {
            None => Vec::new(),
            Some(spot) => batch
                .iter()
                .filter_map(|(expiry, id)| {
                    let t = terms.get(id)?;
                    let mark = usable(deps.marks.get_any(*id), since)?;
                    let q = model_quote(t, &mark, spot, deps.rate, now)?;
                    Some(Point { instrument_id: *id, expiry: *expiry, terms: *t, iv: q.iv, from: q.from, spot, delayed: mark.delayed })
                })
                .collect(),
        };
        if !points.is_empty() {
            store(&deps.pool, underlying_id, venue, now, &points).await.map_err(db)?;
        }
        deps.md.unsubscribe(&lines.owner, &batch_ids);

        let end = (n + 1) * BATCH;
        done += batch.len();
        let expiries_done = last_of.values().filter(|last| **last < end.min(picked.len())).count();
        let (stored, missed) = (points.len(), batch.len() - points.len());
        sweeps.update(key, |s| {
            s.expiries_done = expiries_done;
            s.points += stored;
            s.unpriced += missed;
        });
        if done < picked.len() {
            tokio::time::sleep(PAUSE).await;
        }
    }

    sqlx::query("DELETE FROM option_iv_point WHERE underlying_id = $1 AND venue = $2 AND observed_at < now() - make_interval(days => $3)")
        .bind(underlying_id)
        .bind(venue)
        .bind(KEEP_DAYS)
        .execute(&deps.pool)
        .await
        .map_err(db)?;
    drop(lines);
    Ok(())
}

// ---------------------------------------------------------------------------
// API
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SurfaceParams {
    /// The options market's venue, e.g. `OPRA`.
    pub venue: String,
}

/// One contract's implied volatility from the last sweep.
#[derive(Debug, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct IvPoint {
    pub instrument_id: i64,
    pub expiry: NaiveDate,
    pub expires_at: DateTime<Utc>,
    pub strike: f64,
    /// `CALL` or `PUT`.
    pub kind: String,
    pub iv: f64,
    /// The option price the IV was solved from: `mid`, else `last`.
    pub from: String,
    /// The underlying's price used.
    pub spot: f64,
    pub delayed: bool,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Surface {
    /// The latest IV of each unexpired contract the last sweep priced (within 7 days).
    pub points: Vec<IvPoint>,
    /// The last sweep started since the OMS started, if any.
    pub sweep: Option<SweepStatus>,
}

/// The points of the latest sweep: rows within an hour of the newest one, the
/// latest per contract, unexpired, from the last 7 days.
pub async fn latest_points(pool: &PgPool, underlying_id: i64, venue: &str) -> sqlx::Result<Vec<IvPoint>> {
    sqlx::query_as(
        "WITH mine AS ( \
            SELECT * FROM option_iv_point \
             WHERE underlying_id = $1 AND venue = $2 AND expires_at > now() AND observed_at > now() - interval '7 days'), \
         latest AS (SELECT max(observed_at) AS at FROM mine) \
         SELECT DISTINCT ON (m.instrument_id) \
                m.instrument_id, m.expiry_date AS expiry, m.expires_at, m.strike::float8 AS strike, m.option_kind AS kind, \
                m.iv, m.price_from AS \"from\", m.spot, m.delayed, m.observed_at \
           FROM mine m, latest WHERE m.observed_at > latest.at - interval '1 hour' \
          ORDER BY m.instrument_id, m.observed_at DESC",
    )
    .bind(underlying_id)
    .bind(venue)
    .fetch_all(pool)
    .await
}

fn internal(e: sqlx::Error) -> ApiError {
    ApiError { status: StatusCode::INTERNAL_SERVER_ERROR, message: format!("iv surface: {e}") }
}

/// Get the implied volatility surface of an underlying's options
///
/// The IVs that the last sweep stored, for the term structure and the volatility
/// surface, with the sweep's progress. Empty until a sweep has run.
#[utoipa::path(
    get, path = "/instruments/{id}/options/surface", tag = "orders",
    params(("id" = i64, Path, description = "Underlying instrument id"), SurfaceParams),
    responses((status = 200, description = "Stored IVs and the sweep status", body = Surface)),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_surface(State(state): State<AppState>, Path(id): Path<i64>, Query(q): Query<SurfaceParams>) -> Result<Json<Surface>, ApiError> {
    let points = latest_points(state.pool(), id, &q.venue).await.map_err(internal)?;
    Ok(Json(Surface { points, sweep: state.vol_sweeps().status(id, &q.venue) }))
}

/// Start an IV sweep of an underlying's options
///
/// Prices the strikes nearest 80, 85, … 120 % of the underlying's price on every
/// listed expiry, a batch at a time,
/// with market data lines nobody else is using, and stores their IVs. One sweep
/// runs at a time; a second one queues. Starting a sweep that is already queued
/// or running returns its status.
#[utoipa::path(
    post, path = "/instruments/{id}/options/surface/sweep", tag = "orders",
    params(("id" = i64, Path, description = "Underlying instrument id"), SurfaceParams),
    responses(
        (status = 202, description = "The sweep's status", body = SweepStatus),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn start_sweep(State(state): State<AppState>, Path(id): Path<i64>, Query(q): Query<SurfaceParams>) -> Result<(StatusCode, Json<SweepStatus>), ApiError> {
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM instrument WHERE id = $1)")
        .bind(id)
        .fetch_one(state.pool())
        .await
        .map_err(internal)?;
    if !known {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: "instrument not found".into() });
    }
    let status = state.vol_sweeps().start(Deps::of(&state), id, &q.venue);
    Ok((StatusCode::ACCEPTED, Json(status)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruments_api::ChainLeg;

    fn row(strike: f64, call: Option<i64>, put: Option<i64>) -> ChainRow {
        let leg = |id: Option<i64>| id.map(|instrument_id| ChainLeg { instrument_id, symbol: format!("C{instrument_id}") });
        ChainRow { strike, call: leg(call), put: leg(put) }
    }

    #[test]
    fn picks_a_strike_per_moneyness_by_its_out_of_the_money_side() {
        let rows: Vec<ChainRow> = (0..41).map(|i| row(80.0 + i as f64, Some(100 + i), Some(200 + i))).collect();
        // spot 100.4: 90 % → 90.36 → 90, 100 % → 100, 110 % → 110.44 → 110
        let ids = pick_contracts(&rows, 100.4, &[0.9, 1.0, 1.1]);
        assert_eq!(ids, vec![210, 220, 120, 130], "put 90, both at 100, call 110");
    }

    #[test]
    fn far_targets_collapse_onto_the_last_strike_and_one_side_listed_is_used() {
        let rows = vec![row(95.0, Some(1), None), row(100.0, Some(2), Some(3)), row(105.0, None, Some(4)), row(110.0, None, None)];
        assert_eq!(pick_contracts(&rows, 100.0, &[0.8, 0.9, 1.0, 1.1, 1.2]), vec![1, 3, 2, 4]);
        assert_eq!(pick_contracts(&[], 100.0, &[1.0]), Vec::<i64>::new());
    }

    #[test]
    fn a_stale_or_empty_mark_is_not_used() {
        let since = Utc::now();
        let mark = |age: i64, bid: f64, ask: f64, last: Option<f64>| Mark { bid, ask, last, ts: since - chrono::Duration::seconds(age), source: "T", delayed: false };
        assert!(usable(Some(mark(5, 1.0, 1.1, None)), since).is_some());
        assert!(usable(Some(mark(5, 0.0, 0.0, Some(1.2))), since).is_some(), "a last alone will do");
        assert!(usable(Some(mark(5, 0.0, 0.0, None)), since).is_none(), "no price");
        assert!(usable(Some(mark(600, 1.0, 1.1, None)), since).is_none(), "from before the sweep");
    }

    async fn test_pool() -> PgPool {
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
            .unwrap()
    }

    /// A sweep stores the IVs of the priced contracts, counts the rest, frees its
    /// lines, and the surface reads the points back.
    #[tokio::test]
    #[ignore]
    async fn a_sweep_stores_ivs_and_lets_its_lines_go() {
        let pool = test_pool().await;
        let tag = uuid::Uuid::new_v4().simple().to_string()[..8].to_uppercase();
        let sym = format!("VS{tag}");
        let underlying: i64 = sqlx::query_scalar(
            "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNYS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&sym)
        .fetch_one(&pool)
        .await
        .unwrap();
        let expiry = (Utc::now() + chrono::Duration::days(30)).date_naive();
        let mut ids = HashMap::new();
        for (strike, kind) in [(95.0, "PUT"), (100.0, "PUT"), (100.0, "CALL"), (105.0, "CALL")] {
            let s = format!("{sym}{}{}{:08}", expiry.format("%y%m%d"), &kind[..1], (strike * 1000.0) as i64);
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
                 VALUES ($1, 'OPRA', $1, 'EQUITY', 'OPTION', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
            )
            .bind(&s)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO instrument_derivative (instrument_id, underlying_id, underlying_symbol, option_kind, strike_price, expiry_date) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(id)
            .bind(underlying)
            .bind(&sym)
            .bind(kind)
            .bind(strike)
            .bind(expiry)
            .execute(&pool)
            .await
            .unwrap();
            ids.insert((strike as i64, kind), id);
        }

        let marks = MarkStore::default();
        marks.set(underlying, 99.95, 100.05, None, "T", false);
        marks.set(ids[&(95, "PUT")], 1.0, 1.1, None, "T", false);
        marks.set(ids[&(100, "PUT")], 2.8, 3.0, None, "T", false);
        marks.set(ids[&(100, "CALL")], 3.1, 3.3, None, "T", true);
        // the 105 call never quotes
        let md = gateway::md::MarketDataGateway::new(gateway::stream_health::StreamHealthRegistry::new()).0.handle();
        let deps = Deps { pool: pool.clone(), md: md.clone(), marks, rate: 0.04 };
        let sweeps = Sweeps::default();
        let key = (underlying, "OPRA".to_string());
        sweeps.status.lock().unwrap().insert(key.clone(), SweepStatus::queued(Utc::now()));
        // the 105 call's batch waits out WAIT (10 s) for it
        sweep(&deps, &sweeps, &key).await.expect("the sweep runs");

        let s = sweeps.status(underlying, "OPRA").unwrap();
        assert_eq!((s.expiries, s.expiries_done, s.points, s.unpriced), (1, 1, 3, 1), "{s:?}");
        assert_eq!(md.priority(underlying), None, "the sweep's lines are let go");
        assert_eq!(md.priority(ids[&(100, "CALL")]), None);

        let points = latest_points(&pool, underlying, "OPRA").await.unwrap();
        assert_eq!(points.len(), 3);
        let call = points.iter().find(|p| p.instrument_id == ids[&(100, "CALL")]).unwrap();
        assert_eq!((call.kind.as_str(), call.strike, call.from.as_str(), call.delayed), ("CALL", 100.0, "mid", true));
        assert!(call.iv > 0.1 && call.iv < 0.5 && (call.spot - 100.0).abs() < 1e-9, "{call:?}");

        sqlx::query("DELETE FROM public.instrument WHERE id = ANY($1)").bind(ids.values().copied().collect::<Vec<_>>()).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM public.instrument WHERE id = $1").bind(underlying).execute(&pool).await.unwrap();
    }
}
