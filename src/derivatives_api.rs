//! Derivatives of an instrument for the Trade screen's Options and Futures tabs.
//!
//! The tab opens, asks `GET /instruments/{id}/derivatives` for one entry per
//! market that lists contracts on the instrument, and shows the chain
//! (`/options`) or contract list (`/futures`) once the entry reads `ready`.
//!
//! Contracts load on demand: a load job asks the market's contract sources in
//! the venue's Data feeds order (first answer wins, a failure falls through to
//! the next) and stores the result in `derivative_listing`. A GET that finds
//! no listing and no running job starts the load itself, so the client only
//! polls; `POST .../load` is for an explicit reload. Running jobs are kept in
//! memory only: they are short, and a restart simply loads again on the next
//! tab open.
//!
//! No provider is named here: products come from the venue order and the
//! registered `ContractSources`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use dataprovider::InstrumentRef;
use gateway::md::contracts::{ContractKindTag, ContractSource};
use gateway::md::products::products;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::derivative_markets::{self, DerivativeMarket, MarketKind, UnderlyingInfo};
use crate::handlers::ApiError;
use crate::instruments_api::{ChainLeg, ChainRow};

/// How long one source may take to list a market's contracts before the next is asked.
const LIST_TIMEOUT: Duration = Duration::from_secs(120);

/// UTC time of day the daily refresh runs.
const REFRESH_AT: (u32, u32) = (2, 0);

/// Which listing a load is for: (underlying instrument id, market venue, kind).
pub type LoadKey = (i64, String, ContractKindTag);

/// The loads running now, one per key, with their job ids.
#[derive(Clone, Default)]
pub struct Loads(Arc<Mutex<HashMap<LoadKey, Uuid>>>);

impl Loads {
    pub fn running(&self, key: &LoadKey) -> bool {
        self.0.lock().unwrap().contains_key(key)
    }

    /// Claim `key` for a new job: `Ok(new id)`, or `Err(running job's id)`.
    fn claim(&self, key: &LoadKey) -> Result<Uuid, Uuid> {
        let mut running = self.0.lock().unwrap();
        if let Some(id) = running.get(key) {
            return Err(*id);
        }
        let id = Uuid::new_v4();
        running.insert(key.clone(), id);
        Ok(id)
    }

    fn release(&self, key: &LoadKey) {
        self.0.lock().unwrap().remove(key);
    }
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListingStatus {
    /// Contracts are stored; `expiries` lists them.
    Ready,
    /// A load job is running; poll again.
    Loading,
    /// The market lists no contracts on this instrument.
    NotListed,
    /// No product in the venue's Data feeds order can list this kind.
    NoSource,
    /// Every source failed; `error` says why.
    Failed,
}

/// The product contracts come from, as the board names it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Relay {
    pub product: String,
    pub label: String,
}

/// One market that lists options or futures on the instrument.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DerivativesEntry {
    /// `options` or `futures`.
    pub kind: String,
    /// The market's venue code, e.g. `OPRA`.
    pub venue: String,
    pub market_label: String,
    /// First product in the venue's order that can list this kind; null = none.
    pub relay: Option<Relay>,
    pub status: ListingStatus,
    pub error: Option<String>,
    /// Expiry dates of the stored contracts, ascending.
    #[schema(value_type = Vec<String>, format = Date)]
    pub expiries: Vec<NaiveDate>,
    /// Whether any enabled, entitled product quotes the market.
    pub quotes_available: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LoadStarted {
    pub job_id: Uuid,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FutureContractRow {
    pub instrument_id: i64,
    pub symbol: String,
    /// None for a perpetual.
    pub expiry: Option<NaiveDate>,
    pub perpetual: bool,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChainParams {
    /// The options market's venue, e.g. `OPRA`.
    pub venue: String,
    pub expiry: NaiveDate,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct FuturesParams {
    /// The futures market's venue, e.g. `XCME`.
    pub venue: String,
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn tag_of(kind: MarketKind) -> ContractKindTag {
    match kind {
        MarketKind::Options => ContractKindTag::Options,
        MarketKind::Futures => ContractKindTag::Futures,
    }
}

/// The kind as `derivative_listing.kind` and the URL spell it.
fn kind_name(tag: ContractKindTag) -> &'static str {
    match tag {
        ContractKindTag::Options => "options",
        ContractKindTag::Futures => "futures",
    }
}

fn parse_kind(s: &str) -> Option<ContractKindTag> {
    match s {
        "options" => Some(ContractKindTag::Options),
        "futures" => Some(ContractKindTag::Futures),
        _ => None,
    }
}

fn key_of(underlying_id: i64, market: &DerivativeMarket) -> LoadKey {
    (underlying_id, market.venue.clone(), tag_of(market.kind))
}

fn internal(e: sqlx::Error) -> ApiError {
    ApiError { status: StatusCode::INTERNAL_SERVER_ERROR, message: format!("derivatives: {e}") }
}

fn not_found() -> ApiError {
    ApiError { status: StatusCode::NOT_FOUND, message: "instrument not found".into() }
}

/// The instrument, and what market matching needs to know about it. A futures
/// contract (or perpetual) carries its root through `underlying_symbol`.
async fn underlying(pool: &PgPool, id: i64) -> sqlx::Result<Option<(InstrumentRef, UnderlyingInfo)>> {
    let Some(inst) = crate::bars::instrument(pool, id).await? else {
        return Ok(None);
    };
    let future_root: Option<String> = sqlx::query_scalar(
        "SELECT r.code FROM instrument_derivative d JOIN future_root r ON r.code = d.underlying_symbol \
         WHERE d.instrument_id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let info = UnderlyingInfo {
        asset_class: inst.asset_class.clone().unwrap_or_default(),
        instrument_class: inst.instrument_class.clone().unwrap_or_default(),
        venue: inst.venue.clone().unwrap_or_default(),
        future_root,
    };
    Ok(Some((inst, info)))
}

/// The sources that can list `kind` on `venue`, best first: products in the
/// venue's Data feeds order that are enabled, have a registered contract
/// source, and whose source lists that kind.
fn capable_sources(state: &AppState, venue: &str, kind: ContractKindTag) -> Vec<Arc<dyn ContractSource>> {
    let policy = state.venue_policy().current();
    policy
        .order(venue)
        .into_iter()
        .filter(|(code, _)| policy.rank(venue, code).is_some())
        .filter_map(|(code, _)| state.contract_sources().get(&code))
        .filter(|source| source.kinds().contains(&kind))
        .collect()
}

fn relay_of(product: &str) -> Relay {
    let label = products().into_iter().find(|p| p.code == product).map_or(product, |p| p.label).to_string();
    Relay { product: product.to_string(), label }
}

/// Whether an enabled product that quotes is (or may be) entitled to `venue`.
/// An unknown entitlement counts, as it does for marks and bars.
fn quotes_available(
    state: &AppState,
    venue: &str,
    entitlements: &HashMap<(String, String), crate::data_plans::Evidence>,
) -> bool {
    let policy = state.venue_policy().current();
    let catalog = products();
    policy.order(venue).into_iter().any(|(code, _)| {
        let quotes = catalog.iter().any(|p| p.code == code && p.quotes);
        let level = entitlements.get(&(code.clone(), venue.to_string())).map(|e| e.level);
        quotes && policy.rank(venue, &code).is_some() && !crate::data_plans::unentitled(level)
    })
}

/// The broker a product trades through, for storing its contract ids; a
/// data-only vendor has no connector and so no broker.
fn broker_code(product: &str) -> Option<&'static str> {
    gateway::connectors::by_code(product).map(|c| c.manifest().code)
}

// ---------------------------------------------------------------------------
// Stored listings and contracts
// ---------------------------------------------------------------------------

async fn stored_listing(pool: &PgPool, key: &LoadKey) -> sqlx::Result<Option<(String, Option<String>)>> {
    sqlx::query_as("SELECT status, error FROM derivative_listing WHERE underlying_id = $1 AND venue = $2 AND kind = $3")
        .bind(key.0)
        .bind(&key.1)
        .bind(kind_name(key.2))
        .fetch_optional(pool)
        .await
}

/// Record what a load learned. A new row counts as viewed now: a load starts
/// from a tab (or an explicit reload). The refresh never touches `viewed_at`.
async fn save_listing(
    pool: &PgPool,
    key: &LoadKey,
    status: &str,
    product: Option<&str>,
    error: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO derivative_listing (underlying_id, venue, kind, status, product, error, checked_at, viewed_at) \
         VALUES ($1, $2, $3, $4, $5, $6, now(), now()) \
         ON CONFLICT (underlying_id, venue, kind) DO UPDATE SET \
            status = EXCLUDED.status, product = EXCLUDED.product, error = EXCLUDED.error, checked_at = now()",
    )
    .bind(key.0)
    .bind(&key.1)
    .bind(kind_name(key.2))
    .bind(status)
    .bind(product)
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
}

/// The status a listing row stores, read back.
fn parse_status(s: &str) -> ListingStatus {
    match s {
        "ready" => ListingStatus::Ready,
        "not_listed" => ListingStatus::NotListed,
        // The CHECK admits only ready, not_listed and failed.
        _ => ListingStatus::Failed,
    }
}

/// Expiries of the active contracts `market` lists on the instrument: options
/// by their underlying, futures by their root.
async fn expiries(pool: &PgPool, id: i64, market: &DerivativeMarket, info: &UnderlyingInfo) -> sqlx::Result<Vec<NaiveDate>> {
    match market.kind {
        MarketKind::Options => {
            sqlx::query_scalar(
                "SELECT DISTINCT d.expiry_date FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
                 WHERE d.underlying_id = $1 AND i.venue = $2 AND i.instrument_class = 'OPTION' \
                   AND i.status = 'ACTIVE' AND d.expiry_date IS NOT NULL ORDER BY 1",
            )
            .bind(id)
            .bind(&market.venue)
            .fetch_all(pool)
            .await
        }
        MarketKind::Futures => {
            let Some(root) = &info.future_root else { return Ok(vec![]) };
            sqlx::query_scalar(
                "SELECT DISTINCT d.expiry_date FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
                 WHERE d.underlying_symbol = $1 AND i.venue = $2 AND i.instrument_class = 'FUTURE' \
                   AND i.status = 'ACTIVE' AND d.expiry_date IS NOT NULL ORDER BY 1",
            )
            .bind(root)
            .bind(&market.venue)
            .fetch_all(pool)
            .await
        }
    }
}

/// A strike's call and put, as the chain query returns them.
#[derive(sqlx::FromRow)]
struct StrikeRow {
    strike: f64,
    call_id: Option<i64>,
    call_symbol: Option<String>,
    put_id: Option<i64>,
    put_symbol: Option<String>,
}

/// One row per strike of the options `venue` lists on `underlying_id` at
/// `expiry`, call and put side by side; a side never listed is null.
///
/// Two option roots on one underlying (e.g. a weekly next to the monthly) can
/// list the same strike and right on the same date; the lower instrument id
/// is shown then.
pub async fn option_chain(pool: &PgPool, underlying_id: i64, venue: &str, expiry: NaiveDate) -> sqlx::Result<Vec<ChainRow>> {
    let rows: Vec<StrikeRow> = sqlx::query_as(
        "WITH legs AS ( \
            SELECT DISTINCT ON (d.strike_price, d.option_kind) \
                   d.strike_price::float8 AS strike, d.option_kind, i.id, i.symbol \
              FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
             WHERE d.underlying_id = $1 AND i.venue = $2 AND d.expiry_date = $3 \
               AND i.instrument_class = 'OPTION' AND i.status = 'ACTIVE' AND d.strike_price IS NOT NULL \
             ORDER BY d.strike_price, d.option_kind, i.id) \
         SELECT strike, \
                max(id) FILTER (WHERE option_kind = 'CALL') AS call_id, max(symbol) FILTER (WHERE option_kind = 'CALL') AS call_symbol, \
                max(id) FILTER (WHERE option_kind = 'PUT') AS put_id, max(symbol) FILTER (WHERE option_kind = 'PUT') AS put_symbol \
           FROM legs GROUP BY strike ORDER BY strike",
    )
    .bind(underlying_id)
    .bind(venue)
    .bind(expiry)
    .fetch_all(pool)
    .await?;
    let leg = |id: Option<i64>, symbol: Option<String>| match (id, symbol) {
        (Some(instrument_id), Some(symbol)) => Some(ChainLeg { instrument_id, symbol }),
        _ => None,
    };
    Ok(rows
        .into_iter()
        .map(|r| ChainRow { strike: r.strike, call: leg(r.call_id, r.call_symbol), put: leg(r.put_id, r.put_symbol) })
        .collect())
}

/// The futures (and perpetuals) `venue` lists on `root`: perpetuals first,
/// then by expiry.
async fn futures_of(pool: &PgPool, root: &str, venue: &str) -> sqlx::Result<Vec<FutureContractRow>> {
    let rows: Vec<(i64, String, Option<NaiveDate>, bool)> = sqlx::query_as(
        "SELECT i.id, i.symbol, d.expiry_date, i.instrument_class = 'PERPETUAL' \
           FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
          WHERE d.underlying_symbol = $1 AND i.venue = $2 AND i.status = 'ACTIVE' \
            AND i.instrument_class IN ('FUTURE', 'PERPETUAL') \
          ORDER BY i.instrument_class = 'PERPETUAL' DESC, d.expiry_date NULLS FIRST, i.symbol",
    )
    .bind(root)
    .bind(venue)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(instrument_id, symbol, expiry, perpetual)| FutureContractRow { instrument_id, symbol, expiry, perpetual })
        .collect())
}

// ---------------------------------------------------------------------------
// Load jobs
// ---------------------------------------------------------------------------

/// Start loading `market`'s contracts on `underlying`, unless a load for the
/// same listing is already running. Returns the job id (the running one's, if
/// any) and the new job's handle (`None` when an existing job was returned).
pub fn start_load(state: &AppState, underlying: InstrumentRef, market: DerivativeMarket) -> (Uuid, Option<JoinHandle<()>>) {
    let key = key_of(underlying.id, &market);
    let id = match state.derivative_loads().claim(&key) {
        Ok(id) => id,
        Err(running) => return (running, None),
    };
    let state = state.clone();
    let handle = tokio::spawn(async move {
        // Its own task, so a panicking source still releases the key.
        let job_state = state.clone();
        let job_key = key.clone();
        let job = tokio::spawn(async move { load(&job_state, &underlying, &market, &job_key).await });
        let outcome = match job.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("the contract load crashed: {e}")),
        };
        if let Err(error) = outcome {
            tracing::error!(underlying = key.0, venue = %key.1, %error, "contract load failed");
            if let Err(e) = save_listing(state.pool(), &key, "failed", None, Some(&error)).await {
                tracing::error!(error = %e, "could not record the failed contract load");
            }
        }
        state.derivative_loads().release(&key);
    });
    (id, Some(handle))
}

/// Ask each capable source in turn; the first answer is stored (`ready`, or
/// `not_listed` when it lists nothing). When every source fails the listing
/// is `failed` with the last error. With no capable source nothing is
/// recorded, so the entry keeps reading `no_source`.
async fn load(state: &AppState, underlying: &InstrumentRef, market: &DerivativeMarket, key: &LoadKey) -> sqlx::Result<()> {
    let kind = tag_of(market.kind);
    let mut last_failure: Option<(&'static str, String)> = None;
    for source in capable_sources(state, &market.venue, kind) {
        let product = source.product();
        let answer = match tokio::time::timeout(LIST_TIMEOUT, source.list(&market.venue, kind, underlying)).await {
            Ok(answer) => answer,
            Err(_) => Err(format!("no answer within {} s", LIST_TIMEOUT.as_secs())),
        };
        match answer {
            Ok(contracts) => {
                let stored = crate::contracts::upsert(state.pool(), market, underlying.id, broker_code(product), &contracts).await?;
                tracing::info!(underlying = underlying.id, venue = %market.venue, product, ?stored, "contracts loaded");
                let status = if contracts.is_empty() { "not_listed" } else { "ready" };
                return save_listing(state.pool(), key, status, Some(product), None).await;
            }
            Err(error) => {
                tracing::warn!(underlying = underlying.id, venue = %market.venue, product, %error, "contract source failed; trying the next");
                last_failure = Some((product, error));
            }
        }
    }
    match last_failure {
        Some((product, error)) => save_listing(state.pool(), key, "failed", Some(product), Some(&error)).await,
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// The derivatives of an instrument
// ---------------------------------------------------------------------------

/// One entry per market listing contracts on instrument `id`, `None` if there
/// is no such instrument. Starts a load for a listing never loaded (see the
/// module docs) and marks the instrument's listings viewed.
pub async fn derivatives_of(state: &AppState, id: i64) -> sqlx::Result<Option<Vec<DerivativesEntry>>> {
    let pool = state.pool();
    let Some((inst, info)) = underlying(pool, id).await? else {
        return Ok(None);
    };
    sqlx::query("UPDATE derivative_listing SET viewed_at = now() WHERE underlying_id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    let markets = derivative_markets::load(pool).await?;
    let entitlements = crate::data_plans::entitlements(pool).await?;
    let mut out = Vec::new();
    for market in derivative_markets::markets_for(&markets, &info) {
        let key = key_of(id, market);
        let sources = capable_sources(state, &market.venue, key.2);
        let (status, error) = if state.derivative_loads().running(&key) {
            (ListingStatus::Loading, None)
        } else if let Some((status, error)) = stored_listing(pool, &key).await? {
            (parse_status(&status), error)
        } else if sources.is_empty() {
            (ListingStatus::NoSource, None)
        } else {
            start_load(state, inst.clone(), market.clone());
            (ListingStatus::Loading, None)
        };
        out.push(DerivativesEntry {
            kind: kind_name(key.2).to_string(),
            venue: market.venue.clone(),
            market_label: market.label.clone(),
            relay: sources.first().map(|s| relay_of(s.product())),
            status,
            error,
            expiries: expiries(pool, id, market, &info).await?,
            quotes_available: quotes_available(state, &market.venue, &entitlements),
        });
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// List the options and futures markets of an instrument
#[utoipa::path(
    get, path = "/instruments/{id}/derivatives", tag = "orders",
    params(("id" = i64, Path, description = "Instrument id")),
    responses(
        (status = 200, description = "One entry per market listing contracts on the instrument; a listing never loaded starts loading", body = [DerivativesEntry]),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_derivatives(State(state): State<AppState>, Path(id): Path<i64>) -> Result<Json<Vec<DerivativesEntry>>, ApiError> {
    derivatives_of(&state, id).await.map_err(internal)?.map(Json).ok_or_else(not_found)
}

/// Reload a market's contracts on an instrument
#[utoipa::path(
    post, path = "/instruments/{id}/derivatives/{venue}/{kind}/load", tag = "orders",
    params(
        ("id" = i64, Path, description = "Instrument id"),
        ("venue" = String, Path, description = "The market's venue code"),
        ("kind" = String, Path, description = "`options` or `futures`"),
    ),
    responses(
        (status = 202, description = "Loading; a load already running for the listing is returned. Poll GET /instruments/{id}/derivatives", body = LoadStarted),
        (status = 400, description = "Unknown kind"),
        (status = 404, description = "Unknown instrument, or no such market lists on it"),
        (status = 422, description = "No contract source for the market"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn load_derivatives(
    State(state): State<AppState>,
    Path((id, venue, kind)): Path<(i64, String, String)>,
) -> Result<(StatusCode, Json<LoadStarted>), ApiError> {
    let Some(kind) = parse_kind(&kind) else {
        return Err(ApiError { status: StatusCode::BAD_REQUEST, message: format!("unknown kind {kind:?}; options or futures") });
    };
    let (inst, info) = underlying(state.pool(), id).await.map_err(internal)?.ok_or_else(not_found)?;
    let markets = derivative_markets::load(state.pool()).await.map_err(internal)?;
    let Some(market) = derivative_markets::markets_for(&markets, &info)
        .into_iter()
        .find(|m| m.venue == venue && tag_of(m.kind) == kind)
    else {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: format!("no {} market {venue} lists on this instrument", kind_name(kind)) });
    };
    if capable_sources(&state, &market.venue, kind).is_empty() {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!("No contract source for {}: set up a source", market.label),
        });
    }
    let (job_id, _) = start_load(&state, inst, market.clone());
    Ok((StatusCode::ACCEPTED, Json(LoadStarted { job_id })))
}

/// Get the option chain a market lists on an instrument, for one expiry
#[utoipa::path(
    get, path = "/instruments/{id}/options", tag = "orders",
    params(("id" = i64, Path, description = "Underlying instrument id"), ChainParams),
    responses((status = 200, description = "Strike-sorted chain rows; a side never listed is null", body = [ChainRow])),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_options(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<ChainParams>,
) -> Result<Json<Vec<ChainRow>>, ApiError> {
    option_chain(state.pool(), id, &q.venue, q.expiry).await.map(Json).map_err(internal)
}

/// List the futures a market lists on an instrument's root
#[utoipa::path(
    get, path = "/instruments/{id}/futures", tag = "orders",
    params(("id" = i64, Path, description = "A futures contract (its root is used)"), FuturesParams),
    responses(
        (status = 200, description = "Perpetuals first, then by expiry; empty when the instrument has no futures root", body = [FutureContractRow]),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_futures(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<FuturesParams>,
) -> Result<Json<Vec<FutureContractRow>>, ApiError> {
    let (_, info) = underlying(state.pool(), id).await.map_err(internal)?.ok_or_else(not_found)?;
    let Some(root) = info.future_root else { return Ok(Json(vec![])) };
    futures_of(state.pool(), &root, &q.venue).await.map(Json).map_err(internal)
}

// ---------------------------------------------------------------------------
// Daily refresh
// ---------------------------------------------------------------------------

/// The next 02:00 UTC strictly after `now`.
fn next_refresh(now: DateTime<Utc>) -> DateTime<Utc> {
    let today = Utc.from_utc_datetime(&now.date_naive().and_hms_opt(REFRESH_AT.0, REFRESH_AT.1, 0).unwrap());
    if today > now { today } else { today + chrono::Duration::days(1) }
}

/// Listings worth refreshing: viewed in the last 7 days, or on an underlying
/// that is held, directly or through one of its contracts.
async fn listings_to_refresh(pool: &PgPool) -> sqlx::Result<Vec<(i64, String, String)>> {
    sqlx::query_as(
        "SELECT l.underlying_id, l.venue, l.kind FROM derivative_listing l \
          WHERE l.viewed_at > now() - interval '7 days' \
             OR EXISTS (SELECT 1 FROM position p WHERE p.net_qty <> 0 AND ( \
                    p.instrument_id = l.underlying_id::text \
                 OR p.instrument_id IN (SELECT d.instrument_id::text FROM instrument_derivative d \
                                         WHERE d.underlying_id = l.underlying_id))) \
          ORDER BY l.underlying_id, l.venue, l.kind",
    )
    .fetch_all(pool)
    .await
}

/// Reload every listing worth refreshing, one at a time (sources are external
/// services; no burst at 02:00).
async fn refresh_once(state: &AppState) {
    let rows = match listings_to_refresh(state.pool()).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "contract refresh: listings unreadable");
            return;
        }
    };
    let markets = match derivative_markets::load(state.pool()).await {
        Ok(markets) => markets,
        Err(e) => {
            tracing::error!(error = %e, "contract refresh: markets unreadable");
            return;
        }
    };
    tracing::info!(listings = rows.len(), "contract refresh");
    for (underlying_id, venue, kind) in rows {
        let Some(market) = markets.iter().find(|m| m.venue == venue && Some(tag_of(m.kind)) == parse_kind(&kind)) else {
            continue;
        };
        let inst = match crate::bars::instrument(state.pool(), underlying_id).await {
            Ok(Some(inst)) => inst,
            Ok(None) => continue,
            Err(e) => {
                tracing::error!(error = %e, "contract refresh: instrument unreadable");
                continue;
            }
        };
        if let (_, Some(handle)) = start_load(state, inst, market.clone()) {
            let _ = handle.await;
        }
    }
}

/// Background task: refresh viewed and held listings daily at 02:00 UTC, forever.
pub async fn run_daily_refresh(state: AppState) {
    loop {
        let wait = (next_refresh(Utc::now()) - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(wait).await;
        refresh_once(&state).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::venue_sources::VenuePolicy;
    use async_trait::async_trait;
    use chrono::NaiveDate;
    use dataprovider::OptionKind;
    use gateway::md::contracts::ListedContract;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn test_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        // The runtime role's search path: the jobs read oms tables (data plans, positions).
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
            .unwrap()
    }

    /// An equity on XNYS: the OPRA options market lists on it.
    async fn equity(pool: &PgPool) -> InstrumentRef {
        let symbol = format!("Z{}", &Uuid::new_v4().simple().to_string()[..7]).to_uppercase();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNYS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol)
        .fetch_one(pool)
        .await
        .unwrap();
        crate::bars::instrument(pool, id).await.unwrap().unwrap()
    }

    async fn cleanup(pool: &PgPool, underlying_id: i64) {
        sqlx::query(
            "DELETE FROM public.instrument WHERE id IN \
               (SELECT instrument_id FROM public.instrument_derivative WHERE underlying_id = $1)",
        )
        .bind(underlying_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM public.instrument WHERE id = $1").bind(underlying_id).execute(pool).await.unwrap();
    }

    fn expiry() -> NaiveDate {
        NaiveDate::from_ymd_opt(2027, 1, 15).unwrap()
    }

    fn option(underlying: &str, right: OptionKind, strike: f64) -> ListedContract {
        ListedContract {
            kind: ContractKindTag::Options,
            underlying_symbol: underlying.into(),
            option_root: None,
            expiry: expiry(),
            right: Some(right),
            strike: Some(strike),
            multiplier: 100.0,
            exchange_symbol: None,
            provider_id: None,
        }
    }

    enum Answer {
        Contracts(Vec<ListedContract>),
        Fail(&'static str),
    }

    /// A contract source that counts its calls and answers as told, after an
    /// optional delay (to hold a load open while a second one is asked for).
    struct Fake {
        product: &'static str,
        answer: Answer,
        delay: Duration,
        calls: AtomicUsize,
    }

    impl Fake {
        fn new(product: &'static str, answer: Answer) -> Arc<Fake> {
            Arc::new(Fake { product, answer, delay: Duration::ZERO, calls: AtomicUsize::new(0) })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ContractSource for Fake {
        fn product(&self) -> &'static str {
            self.product
        }
        fn kinds(&self) -> &'static [ContractKindTag] {
            &[ContractKindTag::Options]
        }
        async fn list(&self, _: &str, _: ContractKindTag, _: &InstrumentRef) -> Result<Vec<ListedContract>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            match &self.answer {
                Answer::Contracts(c) => Ok(c.clone()),
                Answer::Fail(why) => Err((*why).to_string()),
            }
        }
    }

    /// A state whose OPRA order is `products` (enabled, in that order) with `sources` registered.
    fn state(pool: &PgPool, products: &[&str], sources: Vec<Arc<Fake>>) -> AppState {
        let state = crate::handlers::tests::test_app_state(pool.clone());
        let rows: Vec<(&str, &str, i32, bool)> =
            products.iter().enumerate().map(|(rank, p)| ("OPRA", *p, rank as i32, true)).collect();
        state.venue_policy().set(VenuePolicy::from_rows(&rows));
        for s in sources {
            state.contract_sources().set(s);
        }
        state
    }

    fn opra_key(id: i64) -> LoadKey {
        (id, "OPRA".to_string(), ContractKindTag::Options)
    }

    /// Wait (up to 5 s) for the load on `key` to finish.
    async fn settle(state: &AppState, key: &LoadKey) {
        for _ in 0..100 {
            if !state.derivative_loads().running(key) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("load did not finish");
    }

    async fn opra_entry(state: &AppState, id: i64) -> DerivativesEntry {
        let entries = derivatives_of(state, id).await.unwrap().expect("instrument exists");
        entries.into_iter().find(|e| e.venue == "OPRA" && e.kind == "options").expect("OPRA options entry")
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn empty_answer_is_cached_as_not_listed() {
        let pool = test_pool().await;
        let u = equity(&pool).await;
        let source = Fake::new("FAKE_EMPTY", Answer::Contracts(vec![]));
        let state = state(&pool, &["FAKE_EMPTY"], vec![source.clone()]);

        // No listing yet: the GET starts the load.
        let first = opra_entry(&state, u.id).await;
        assert_eq!(first.status, ListingStatus::Loading);
        settle(&state, &opra_key(u.id)).await;

        let second = opra_entry(&state, u.id).await;
        assert_eq!(second.status, ListingStatus::NotListed);
        assert!(second.expiries.is_empty());
        assert_eq!(second.relay.as_ref().map(|r| r.product.as_str()), Some("FAKE_EMPTY"));
        // The cached answer: the second GET started no job.
        assert!(!state.derivative_loads().running(&opra_key(u.id)));
        assert_eq!(source.calls(), 1);

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn failing_source_falls_through_and_reports() {
        let pool = test_pool().await;
        let u = equity(&pool).await;
        let down = Fake::new("FAKE_DOWN", Answer::Fail("not connected"));
        let up = Fake::new("FAKE_UP", Answer::Contracts(vec![option(&u.symbol, OptionKind::Call, 100.0)]));
        let state = state(&pool, &["FAKE_DOWN", "FAKE_UP"], vec![down.clone(), up.clone()]);

        // A errs, B answers: ready via B.
        let market = opra_market(&pool).await;
        let (_, handle) = start_load(&state, u.clone(), market.clone());
        handle.expect("a new load").await.unwrap();
        let entry = opra_entry(&state, u.id).await;
        assert_eq!(entry.status, ListingStatus::Ready);
        assert_eq!(entry.error, None);
        assert_eq!(entry.expiries, vec![expiry()]);
        let product: Option<String> = sqlx::query_scalar(
            "SELECT product FROM derivative_listing WHERE underlying_id = $1 AND venue = 'OPRA' AND kind = 'options'",
        )
        .bind(u.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(product.as_deref(), Some("FAKE_UP"));
        assert_eq!((down.calls(), up.calls()), (1, 1));

        // Both err: failed, with the last error.
        let other = Fake::new("FAKE_OTHER", Answer::Fail("rate limited"));
        let state = self::state(&pool, &["FAKE_DOWN", "FAKE_OTHER"], vec![down.clone(), other]);
        let (_, handle) = start_load(&state, u.clone(), market);
        handle.expect("a new load").await.unwrap();
        let entry = opra_entry(&state, u.id).await;
        assert_eq!(entry.status, ListingStatus::Failed);
        assert_eq!(entry.error.as_deref(), Some("rate limited"));

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn no_capable_product_is_no_source() {
        let pool = test_pool().await;
        let u = equity(&pool).await;
        // A product in the order without a registered source, and a registered
        // source whose product is not in the order: neither can list.
        let stray = Fake::new("FAKE_STRAY", Answer::Contracts(vec![]));
        let state = state(&pool, &["FAKE_NOSOURCE"], vec![stray.clone()]);

        let entry = opra_entry(&state, u.id).await;
        assert_eq!(entry.status, ListingStatus::NoSource);
        assert!(entry.relay.is_none());
        assert!(!state.derivative_loads().running(&opra_key(u.id)));
        assert_eq!(stray.calls(), 0);

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn concurrent_loads_share_one_job() {
        let pool = test_pool().await;
        let u = equity(&pool).await;
        let slow = Arc::new(Fake {
            product: "FAKE_SLOW",
            answer: Answer::Contracts(vec![]),
            delay: Duration::from_millis(300),
            calls: AtomicUsize::new(0),
        });
        let state = state(&pool, &["FAKE_SLOW"], vec![slow.clone()]);
        let market = opra_market(&pool).await;

        let (first, handle) = start_load(&state, u.clone(), market.clone());
        let (second, again) = start_load(&state, u.clone(), market);
        assert_eq!(first, second, "the running job is returned");
        assert!(again.is_none(), "no second job");
        handle.unwrap().await.unwrap();
        assert_eq!(slow.calls(), 1);
        assert!(!state.derivative_loads().running(&opra_key(u.id)));

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn chain_groups_calls_and_puts_by_strike() {
        let pool = test_pool().await;
        let u = equity(&pool).await;
        let contracts = vec![
            option(&u.symbol, OptionKind::Call, 100.0),
            option(&u.symbol, OptionKind::Put, 100.0),
            option(&u.symbol, OptionKind::Call, 105.0),
            option(&u.symbol, OptionKind::Put, 95.0),
        ];
        let source = Fake::new("FAKE_CHAIN", Answer::Contracts(contracts));
        let state = state(&pool, &["FAKE_CHAIN"], vec![source]);
        let (_, handle) = start_load(&state, u.clone(), opra_market(&pool).await);
        handle.unwrap().await.unwrap();

        let rows: Vec<ChainRow> = option_chain(&pool, u.id, "OPRA", expiry()).await.unwrap();
        let strikes: Vec<f64> = rows.iter().map(|r| r.strike).collect();
        assert_eq!(strikes, vec![95.0, 100.0, 105.0]);
        assert!(rows[0].call.is_none() && rows[0].put.is_some());
        let atm = &rows[1];
        assert!(atm.call.as_ref().unwrap().symbol.ends_with("C00100000"));
        assert!(atm.put.as_ref().unwrap().symbol.ends_with("P00100000"));
        assert!(rows[2].call.is_some() && rows[2].put.is_none());
        // Another expiry has no rows.
        assert!(option_chain(&pool, u.id, "OPRA", expiry().succ_opt().unwrap()).await.unwrap().is_empty());

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn refresh_covers_listings_viewed_in_the_last_week() {
        let pool = test_pool().await;
        let recent = equity(&pool).await;
        let stale = equity(&pool).await;
        for (u, viewed_days_ago) in [(&recent, 1), (&stale, 8)] {
            sqlx::query(
                "INSERT INTO derivative_listing (underlying_id, venue, kind, status, viewed_at) \
                 VALUES ($1, 'OPRA', 'options', 'ready', now() - make_interval(days => $2))",
            )
            .bind(u.id)
            .bind(viewed_days_ago)
            .execute(&pool)
            .await
            .unwrap();
        }
        let due: Vec<i64> = listings_to_refresh(&pool).await.unwrap().into_iter().map(|r| r.0).collect();
        assert!(due.contains(&recent.id));
        assert!(!due.contains(&stale.id), "not viewed for 8 days and not held");

        // A GET marks the listing viewed again.
        let state = state(&pool, &[], vec![]);
        derivatives_of(&state, stale.id).await.unwrap();
        let due: Vec<i64> = listings_to_refresh(&pool).await.unwrap().into_iter().map(|r| r.0).collect();
        assert!(due.contains(&stale.id));

        cleanup(&pool, recent.id).await;
        cleanup(&pool, stale.id).await;
    }

    #[test]
    fn refresh_runs_at_0200_utc() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert_eq!(next_refresh(at("2026-12-03T01:59:00Z")), at("2026-12-03T02:00:00Z"));
        assert_eq!(next_refresh(at("2026-12-03T02:00:00Z")), at("2026-12-04T02:00:00Z"));
        assert_eq!(next_refresh(at("2026-12-03T23:00:00Z")), at("2026-12-04T02:00:00Z"));
    }

    async fn opra_market(pool: &PgPool) -> DerivativeMarket {
        crate::derivative_markets::load(pool)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.venue == "OPRA" && m.kind == MarketKind::Options)
            .unwrap()
    }
}
