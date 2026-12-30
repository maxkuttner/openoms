//! Derivatives of an instrument for the Trade screen's Options and Futures tabs.
//!
//! The tab opens, asks `GET /instruments/{id}/derivatives` for one entry per
//! market that lists contracts on the instrument, and shows the chain
//! (`/options`) or contract list (`/futures`) once the entry reads `ready`.
//!
//! Contracts load on demand: a load job asks the market's contract sources in
//! the venue's Data feeds order (first answer wins, a failure falls through to
//! the next) and stores the result in `derivative_listing`. The GET has no
//! side effects (a header pick asks it to decide which tabs to show, and must
//! not probe a source): a listing never loaded reads `not_loaded`, and the tab,
//! once opened, starts the load with `POST .../load` and polls the GET while it
//! reads `loading`. The same POST reloads a failed listing. Running jobs are kept in
//! memory only: they are short, and a restart simply loads again on the next
//! tab open. At most [`MAX_CONCURRENT_LOADS`] run at once.
//!
//! A listing belongs to the options' underlying instrument, or, for futures, to
//! the futures root: every contract of one root shares one listing and one load.
//!
//! No provider is named here: products come from the venue order and the
//! registered `ContractSources`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, NaiveDate, Utc};
use dataprovider::InstrumentRef;
use gateway::md::contracts::{ContractKindTag, ContractSource};
use gateway::md::products::products;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::derivative_markets::{self, DerivativeMarket, IdentityScheme, MarketKind, UnderlyingInfo};
use crate::handlers::ApiError;
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::instruments_api::{ChainLeg, ChainRow};

/// How long one source may take to list a market's contracts before the next is asked.
const LIST_TIMEOUT: Duration = Duration::from_secs(120);

/// Loads running against sources at once (tab opens, reloads and the refresh together).
const MAX_CONCURRENT_LOADS: usize = 4;

/// UTC time of day the daily refresh runs.
const REFRESH_AT: (u32, u32) = (2, 0);

/// What a listing is about: an underlying instrument, or a futures root.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Subject {
    Underlying(i64),
    Root(String),
}

/// One listing: its subject, the market venue and the kind.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LoadKey {
    pub subject: Subject,
    pub venue: String,
    pub kind: ContractKindTag,
}

impl LoadKey {
    fn underlying_id(&self) -> Option<i64> {
        match &self.subject {
            Subject::Underlying(id) => Some(*id),
            Subject::Root(_) => None,
        }
    }

    fn root(&self) -> Option<&str> {
        match &self.subject {
            Subject::Underlying(_) => None,
            Subject::Root(root) => Some(root),
        }
    }
}

/// The listing `market` keeps for an instrument: futures by the instrument's
/// root (a futures market only matches an instrument that has one), anything
/// else by the instrument itself.
pub fn listing_key(instrument_id: i64, future_root: Option<&str>, market: &DerivativeMarket) -> LoadKey {
    let subject = match (market.kind, future_root) {
        (MarketKind::Futures, Some(root)) => Subject::Root(root.to_string()),
        _ => Subject::Underlying(instrument_id),
    };
    LoadKey { subject, venue: market.venue.clone(), kind: tag_of(market.kind) }
}

/// The loads running now, one per listing, with their job ids; and the permits
/// that cap how many ask their sources at once.
#[derive(Clone)]
pub struct Loads {
    running: Arc<Mutex<HashMap<LoadKey, Uuid>>>,
    permits: Arc<Semaphore>,
}

impl Default for Loads {
    fn default() -> Self {
        Self { running: Arc::default(), permits: Arc::new(Semaphore::new(MAX_CONCURRENT_LOADS)) }
    }
}

impl Loads {
    pub fn running(&self, key: &LoadKey) -> bool {
        self.running.lock().unwrap().contains_key(key)
    }

    /// Claim `key` for a new job: `Ok(new id)`, or `Err(running job's id)`.
    fn claim(&self, key: &LoadKey) -> Result<Uuid, Uuid> {
        let mut running = self.running.lock().unwrap();
        if let Some(id) = running.get(key) {
            return Err(*id);
        }
        let id = Uuid::new_v4();
        running.insert(key.clone(), id);
        Ok(id)
    }

    fn release(&self, key: &LoadKey) {
        self.running.lock().unwrap().remove(key);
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
    /// Never loaded and no job running; `POST .../load` starts one.
    NotLoaded,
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
    /// Why the last load failed. Set with `ready`/`not_listed` too when a
    /// reload failed and the earlier answer was kept.
    pub error: Option<String>,
    /// Expiry dates of the stored contracts, ascending.
    #[schema(value_type = Vec<String>, format = Date)]
    pub expiries: Vec<NaiveDate>,
    /// Option roots of the stored contracts (e.g. SPX and SPXW), ascending;
    /// empty for futures and for markets without OCC symbols.
    pub roots: Vec<String>,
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
#[into_params(parameter_in = Query)]
pub struct ChainParams {
    /// The options market's venue, e.g. `OPRA`.
    pub venue: String,
    pub expiry: NaiveDate,
    /// Option root (e.g. `SPXW`). Default: the root named like the underlying
    /// if it lists this expiry, else the first root listing it.
    pub root: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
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
/// source, and whose source lists that kind on that venue. Enabled, not ranked: a product
/// that prices a different market (never ranked for prices) may still relay
/// the market's contract list.
pub(crate) fn capable_sources(state: &AppState, venue: &str, kind: ContractKindTag) -> Vec<Arc<dyn ContractSource>> {
    let policy = state.venue_policy().current();
    policy
        .order(venue)
        .into_iter()
        .filter(|(_, enabled)| *enabled)
        .filter_map(|(code, _)| state.contract_sources().get(&code))
        .filter(|source| source.lists(venue, kind))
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

/// A futures root as a contract source is asked about it: by its code, on
/// its market. A root is not an instrument, so it has no id.
pub(crate) fn root_instrument(root: &str, venue: &str) -> InstrumentRef {
    InstrumentRef { id: 0, symbol: root.to_string(), instrument_class: None, asset_class: None, venue: Some(venue.to_string()) }
}

/// The broker a product trades through, for storing its contract ids; a
/// data-only vendor has no connector and so no broker.
pub(crate) fn broker_code(product: &str) -> Option<&'static str> {
    gateway::connectors::by_code(product).map(|c| c.manifest().code)
}

// ---------------------------------------------------------------------------
// Stored listings
// ---------------------------------------------------------------------------

/// The listing's stored status and error, if it was ever loaded.
async fn stored_listing(pool: &PgPool, key: &LoadKey) -> sqlx::Result<Option<(String, Option<String>)>> {
    sqlx::query_as(
        "SELECT status, error FROM derivative_listing \
          WHERE underlying_id IS NOT DISTINCT FROM $1 AND future_root IS NOT DISTINCT FROM $2 \
            AND venue = $3 AND kind = $4",
    )
    .bind(key.underlying_id())
    .bind(key.root())
    .bind(&key.venue)
    .bind(kind_name(key.kind))
    .fetch_optional(pool)
    .await
}

/// Record what a load learned. A new row counts as viewed now: a load starts
/// from a tab (or an explicit reload). The refresh never touches `viewed_at`.
/// Update first, else insert: a row has one of two keys (see migration 0035),
/// and only one load per listing runs at a time.
async fn save_listing(
    pool: &PgPool,
    key: &LoadKey,
    status: &str,
    product: Option<&str>,
    error: Option<&str>,
) -> sqlx::Result<()> {
    let updated = sqlx::query(
        "UPDATE derivative_listing SET status = $5, product = $6, error = $7, checked_at = now() \
          WHERE underlying_id IS NOT DISTINCT FROM $1 AND future_root IS NOT DISTINCT FROM $2 \
            AND venue = $3 AND kind = $4",
    )
    .bind(key.underlying_id())
    .bind(key.root())
    .bind(&key.venue)
    .bind(kind_name(key.kind))
    .bind(status)
    .bind(product)
    .bind(error)
    .execute(pool)
    .await?
    .rows_affected();
    if updated > 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO derivative_listing (underlying_id, future_root, venue, kind, status, product, error, checked_at, viewed_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, now(), now())",
    )
    .bind(key.underlying_id())
    .bind(key.root())
    .bind(&key.venue)
    .bind(kind_name(key.kind))
    .bind(status)
    .bind(product)
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Record a failed load. An earlier answer (`ready` or `not_listed`) is kept
/// with its product, and only the error is noted: a source being down today
/// does not make yesterday's chain wrong.
async fn record_failure(pool: &PgPool, key: &LoadKey, product: Option<&str>, error: &str) -> sqlx::Result<()> {
    let earlier = stored_listing(pool, key).await?;
    if matches!(earlier, Some((ref status, _)) if status == "ready" || status == "not_listed") {
        tracing::warn!(?key, %error, "contract reload failed; the earlier listing is kept");
        return sqlx::query(
            "UPDATE derivative_listing SET error = $5 \
              WHERE underlying_id IS NOT DISTINCT FROM $1 AND future_root IS NOT DISTINCT FROM $2 \
                AND venue = $3 AND kind = $4",
        )
        .bind(key.underlying_id())
        .bind(key.root())
        .bind(&key.venue)
        .bind(kind_name(key.kind))
        .bind(error)
        .execute(pool)
        .await
        .map(|_| ());
    }
    save_listing(pool, key, "failed", product, Some(error)).await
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

// ---------------------------------------------------------------------------
// Stored contracts
// ---------------------------------------------------------------------------

/// An unpadded OCC symbol (root, YYMMDD, C/P, 8-digit strike): its root is
/// everything before the last 15 characters.
const OCC_SYMBOL: &str = "^[A-Z0-9]+[0-9]{6}[CP][0-9]{8}$";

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

/// OCC roots of the active options `market` lists on `underlying_id`
/// (only `expiry`'s, when given), ascending. Empty unless the market uses OCC symbols.
async fn option_roots(
    pool: &PgPool,
    underlying_id: i64,
    market: &DerivativeMarket,
    expiry: Option<NaiveDate>,
) -> sqlx::Result<Vec<String>> {
    if market.kind != MarketKind::Options || market.identity_scheme != IdentityScheme::Occ {
        return Ok(vec![]);
    }
    sqlx::query_scalar(
        "SELECT DISTINCT left(i.symbol, length(i.symbol) - 15) \
           FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
          WHERE d.underlying_id = $1 AND i.venue = $2 AND i.instrument_class = 'OPTION' AND i.status = 'ACTIVE' \
            AND i.symbol ~ $3 AND ($4::date IS NULL OR d.expiry_date = $4) \
          ORDER BY 1",
    )
    .bind(underlying_id)
    .bind(&market.venue)
    .bind(OCC_SYMBOL)
    .bind(expiry)
    .fetch_all(pool)
    .await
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
/// `expiry`, call and put side by side; a side never listed is null. With a
/// `root`, only that OCC root's contracts (SPX and SPXW never mix).
pub async fn option_chain(
    pool: &PgPool,
    underlying_id: i64,
    venue: &str,
    expiry: NaiveDate,
    root: Option<&str>,
) -> sqlx::Result<Vec<ChainRow>> {
    let rows: Vec<StrikeRow> = sqlx::query_as(
        "WITH legs AS ( \
            SELECT DISTINCT ON (d.strike_price, d.option_kind) \
                   d.strike_price::float8 AS strike, d.option_kind, i.id, i.symbol \
              FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
             WHERE d.underlying_id = $1 AND i.venue = $2 AND d.expiry_date = $3 \
               AND i.instrument_class = 'OPTION' AND i.status = 'ACTIVE' AND d.strike_price IS NOT NULL \
               AND ($4::text IS NULL OR (i.symbol ~ $5 AND left(i.symbol, length(i.symbol) - 15) = $4)) \
             ORDER BY d.strike_price, d.option_kind, i.id) \
         SELECT strike, \
                max(id) FILTER (WHERE option_kind = 'CALL') AS call_id, max(symbol) FILTER (WHERE option_kind = 'CALL') AS call_symbol, \
                max(id) FILTER (WHERE option_kind = 'PUT') AS put_id, max(symbol) FILTER (WHERE option_kind = 'PUT') AS put_symbol \
           FROM legs GROUP BY strike ORDER BY strike",
    )
    .bind(underlying_id)
    .bind(venue)
    .bind(expiry)
    .bind(root)
    .bind(OCC_SYMBOL)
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

/// The chain `GET /instruments/{id}/options` serves: `None` for an unknown
/// instrument. Without a `root`, the root named like the underlying is shown
/// if it lists `expiry`, else the first root that does.
pub async fn chain_for(
    pool: &PgPool,
    id: i64,
    venue: &str,
    expiry: NaiveDate,
    root: Option<&str>,
) -> sqlx::Result<Option<Vec<ChainRow>>> {
    let Some((inst, info)) = underlying(pool, id).await? else {
        return Ok(None);
    };
    let markets = derivative_markets::load(pool).await?;
    let Some(market) = derivative_markets::markets_for(&markets, &info)
        .into_iter()
        .find(|m| m.venue == venue && m.kind == MarketKind::Options)
    else {
        return Ok(Some(vec![]));
    };
    let root = match root {
        Some(root) => Some(root.to_string()),
        None => {
            let roots = option_roots(pool, id, market, Some(expiry)).await?;
            let own = crate::contracts::occ_root(&inst.symbol);
            if roots.contains(&own) { Some(own) } else { roots.into_iter().next() }
        }
    };
    option_chain(pool, id, venue, expiry, root.as_deref()).await.map(Some)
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

/// Start loading `market`'s contracts for listing `key`, asking the sources
/// about `underlying` (for futures, any contract of the root), unless a load
/// for the listing is already running. Returns the job id (the running one's,
/// if any) and the new job's handle (`None` when an existing job was returned).
pub fn start_load(
    state: &AppState,
    key: LoadKey,
    underlying: InstrumentRef,
    market: DerivativeMarket,
) -> (Uuid, Option<JoinHandle<()>>) {
    let id = match state.derivative_loads().claim(&key) {
        Ok(id) => id,
        Err(running) => return (running, None),
    };
    let state = state.clone();
    let handle = tokio::spawn(async move {
        // Waits here while too many loads run; the listing reads `loading` meanwhile.
        let permit = state.derivative_loads().permits.clone().acquire_owned().await;
        // Its own task, so a panicking source still releases the key.
        let job_state = state.clone();
        let job_key = key.clone();
        let job = tokio::spawn(async move { load(&job_state, &underlying, &market, &job_key).await });
        let outcome = match job.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("the contract load crashed: {e}")),
        };
        drop(permit);
        if let Err(error) = outcome {
            tracing::error!(?key, %error, "contract load failed");
            if let Err(e) = record_failure(state.pool(), &key, None, &error).await {
                tracing::error!(error = %e, "could not record the failed contract load");
            }
        }
        state.derivative_loads().release(&key);
    });
    (id, Some(handle))
}

/// Ask each capable source in turn; the first answer is stored (`ready`, or
/// `not_listed` when it lists nothing). When every source fails, the last
/// error is recorded (see [`record_failure`]). With no capable source nothing
/// is recorded, so the entry keeps reading `no_source`.
async fn load(state: &AppState, underlying: &InstrumentRef, market: &DerivativeMarket, key: &LoadKey) -> sqlx::Result<()> {
    let kind = key.kind;
    // A futures listing asks about its root, not the contract it was picked from.
    let asked = match &key.subject {
        Subject::Root(root) => root_instrument(root, &market.venue),
        Subject::Underlying(_) => underlying.clone(),
    };
    let mut last_failure: Option<(&'static str, String)> = None;
    for source in capable_sources(state, &market.venue, kind) {
        let product = source.product();
        let answer = match tokio::time::timeout(LIST_TIMEOUT, source.list(&market.venue, kind, &asked)).await {
            Ok(answer) => answer,
            Err(_) => Err(format!("no answer within {} s", LIST_TIMEOUT.as_secs())),
        };
        match answer {
            Ok(contracts) => {
                let stored = crate::contracts::upsert(state.pool(), market, key.underlying_id(), broker_code(product), &contracts).await?;
                tracing::info!(?key, product, ?stored, "contracts loaded");
                let status = if contracts.is_empty() { "not_listed" } else { "ready" };
                return save_listing(state.pool(), key, status, Some(product), None).await;
            }
            Err(error) => {
                tracing::warn!(?key, product, %error, "contract source failed; trying the next");
                last_failure = Some((product, error));
            }
        }
    }
    match last_failure {
        Some((product, error)) => record_failure(state.pool(), key, Some(product), &error).await,
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// The derivatives of an instrument
// ---------------------------------------------------------------------------

/// One entry per market listing contracts on instrument `id`, `None` if there
/// is no such instrument. Starts nothing: a listing never loaded reads
/// `not_loaded` (see the module docs). Marks the instrument's listings viewed.
pub async fn derivatives_of(state: &AppState, id: i64) -> sqlx::Result<Option<Vec<DerivativesEntry>>> {
    let pool = state.pool();
    let Some((_, info)) = underlying(pool, id).await? else {
        return Ok(None);
    };
    sqlx::query("UPDATE derivative_listing SET viewed_at = now() WHERE underlying_id = $1 OR future_root = $2")
        .bind(id)
        .bind(&info.future_root)
        .execute(pool)
        .await?;
    let markets = derivative_markets::load(pool).await?;
    let entitlements = crate::data_plans::entitlements(pool).await?;
    let mut out = Vec::new();
    for market in derivative_markets::markets_for(&markets, &info) {
        let key = listing_key(id, info.future_root.as_deref(), market);
        let sources = capable_sources(state, &market.venue, key.kind);
        let (status, error) = if state.derivative_loads().running(&key) {
            (ListingStatus::Loading, None)
        } else if let Some((status, error)) = stored_listing(pool, &key).await? {
            (parse_status(&status), error)
        } else if sources.is_empty() {
            (ListingStatus::NoSource, None)
        } else {
            (ListingStatus::NotLoaded, None)
        };
        out.push(DerivativesEntry {
            kind: kind_name(key.kind).to_string(),
            venue: market.venue.clone(),
            market_label: market.label.clone(),
            relay: sources.first().map(|s| relay_of(s.product())),
            status,
            error,
            expiries: expiries(pool, id, market, &info).await?,
            roots: option_roots(pool, id, market, None).await?,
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
        (status = 200, description = "One entry per market listing contracts on the instrument; a listing never loaded reads not_loaded (POST .../load starts it)", body = [DerivativesEntry]),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_derivatives(State(state): State<AppState>, Path(id): Path<i64>) -> Result<Json<Vec<DerivativesEntry>>, ApiError> {
    derivatives_of(&state, id).await.map_err(internal)?.map(Json).ok_or_else(not_found)
}

/// Load (or reload) a market's contracts on an instrument
#[utoipa::path(
    post, path = "/instruments/{id}/derivatives/{venue}/{kind}/load", tag = "orders",
    params(
        ("id" = i64, Path, description = "Instrument id"),
        ("venue" = String, Path, description = "The market's venue code"),
        ("kind" = String, Path, description = "`options` or `futures`"),
    ),
    responses(
        (status = 202, description = "Loading (first load or reload); a load already running for the listing is returned. Poll GET /instruments/{id}/derivatives", body = LoadStarted),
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
    let key = listing_key(id, info.future_root.as_deref(), market);
    let (job_id, _) = start_load(&state, key, inst, market.clone());
    Ok((StatusCode::ACCEPTED, Json(LoadStarted { job_id })))
}

/// Get the option chain a market lists on an instrument, for one expiry and root
#[utoipa::path(
    get, path = "/instruments/{id}/options", tag = "orders",
    params(("id" = i64, Path, description = "Underlying instrument id"), ChainParams),
    responses(
        (status = 200, description = "Strike-sorted chain rows of one root; a side never listed is null", body = [ChainRow]),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_options(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<ChainParams>,
) -> Result<Json<Vec<ChainRow>>, ApiError> {
    chain_for(state.pool(), id, &q.venue, q.expiry, q.root.as_deref())
        .await
        .map_err(internal)?
        .map(Json)
        .ok_or_else(not_found)
}

/// The option model's inputs for one expiry of an underlying's options.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OptionModelInputs {
    /// Continuous risk-free rate (0.04 = 4 %): `OMS_RISK_FREE_RATE`, else `[options].risk_free_rate`, else 4 %.
    pub risk_free_rate: f64,
    /// The underlying's continuous dividend yield, set by an admin (0 when not).
    pub dividend_yield: f64,
    /// When the contracts of this expiry stop trading: the venue's instant, else 16:00 New York on the date.
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ModelParams {
    /// The options market's venue, e.g. `OPRA`.
    pub venue: String,
    pub expiry: NaiveDate,
}

/// Get the option model's inputs for one expiry
///
/// The rate, the underlying's dividend yield and the expiry instant that the chain's greeks
/// were computed with, so a client can price the same contracts at another date or volatility.
#[utoipa::path(
    get, path = "/instruments/{id}/options/model", tag = "orders",
    params(("id" = i64, Path, description = "Underlying instrument id"), ModelParams),
    responses(
        (status = 200, description = "The model inputs", body = OptionModelInputs),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_option_model(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<ModelParams>,
) -> Result<Json<OptionModelInputs>, ApiError> {
    let row: Option<(f64, DateTime<Utc>)> = sqlx::query_as(
        "SELECT u.dividend_yield::float8, \
                COALESCE((SELECT min(d.expires_at) FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
                           WHERE d.underlying_id = u.id AND i.venue = $2 AND d.expiry_date = $3 AND i.instrument_class = 'OPTION'), \
                         ($3::date + time '16:00') AT TIME ZONE 'America/New_York') \
           FROM instrument u WHERE u.id = $1",
    )
    .bind(id)
    .bind(&q.venue)
    .bind(q.expiry)
    .fetch_optional(state.pool())
    .await
    .map_err(internal)?;
    let (dividend_yield, expires_at) = row.ok_or_else(not_found)?;
    Ok(Json(OptionModelInputs { risk_free_rate: crate::config::risk_free_rate(), dividend_yield, expires_at }))
}

/// What the Trade screen's analytics panel shows for one instrument, beyond its quote.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct InstrumentFigures {
    pub instrument_class: String,
    pub asset_class: String,
    /// Annual dividend yield an admin set (0.013 = 1.3 %); `None` while it is 0 (not set).
    pub dividend_yield: Option<f64>,
    /// Funding rates the venue applied, newest first (perpetuals only): from the funding
    /// payments the OMS booked, so only times an account held the contract.
    pub funding: Vec<FundingRatePoint>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FundingRatePoint {
    pub paid_at: DateTime<Utc>,
    /// The rate for that interval (0.0001 = 0.01 %).
    pub rate: f64,
}

/// How many funding rates the panel shows.
const FUNDING_POINTS: i64 = 30;

/// An instrument's class, dividend yield and recent funding rates
#[utoipa::path(
    get, path = "/instruments/{id}/figures", tag = "orders",
    params(("id" = i64, Path, description = "Instrument id")),
    responses(
        (status = 200, description = "Class, dividend yield and (perpetuals) recent funding rates", body = InstrumentFigures),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_figures(State(state): State<AppState>, Path(id): Path<i64>) -> Result<Json<InstrumentFigures>, ApiError> {
    let row: Option<(String, String, f64)> = sqlx::query_as(
        "SELECT instrument_class, asset_class, dividend_yield::float8 FROM public.instrument WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(state.pool())
    .await
    .map_err(internal)?;
    let (instrument_class, asset_class, dividend_yield) = row.ok_or_else(not_found)?;
    let dividend_yield = (dividend_yield > 0.0).then_some(dividend_yield);
    let funding = if instrument_class == "PERPETUAL" {
        // One rate per payment time: several accounts paid at the same time share the venue's rate.
        sqlx::query_as::<_, (DateTime<Utc>, f64)>(
            "SELECT paid_at, max(rate)::float8 FROM funding_payment \
              WHERE instrument_id = $1 AND rate IS NOT NULL GROUP BY paid_at ORDER BY paid_at DESC LIMIT $2",
        )
        .bind(id.to_string())
        .bind(FUNDING_POINTS)
        .fetch_all(state.pool())
        .await
        .map_err(internal)?
        .into_iter()
        .map(|(paid_at, rate)| FundingRatePoint { paid_at, rate })
        .collect()
    } else {
        Vec::new()
    };
    Ok(Json(InstrumentFigures { instrument_class, asset_class, dividend_yield, funding }))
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

/// A listing row as the refresh reads it: (underlying_id, future_root, venue, kind).
type ListingRow = (Option<i64>, Option<String>, String, String);

/// Listings worth refreshing: viewed in the last 7 days, or held: the
/// underlying itself, one of its contracts, or any contract of the root.
async fn listings_to_refresh(pool: &PgPool) -> sqlx::Result<Vec<ListingRow>> {
    sqlx::query_as(
        "SELECT l.underlying_id, l.future_root, l.venue, l.kind FROM derivative_listing l \
          WHERE l.viewed_at > now() - interval '7 days' \
             OR EXISTS (SELECT 1 FROM position p WHERE p.net_qty <> 0 AND ( \
                    p.instrument_id = l.underlying_id::text \
                 OR p.instrument_id IN (SELECT d.instrument_id::text FROM instrument_derivative d \
                                         WHERE d.underlying_id = l.underlying_id \
                                            OR d.underlying_symbol = l.future_root))) \
          ORDER BY l.future_root, l.underlying_id, l.venue, l.kind",
    )
    .fetch_all(pool)
    .await
}

/// The instrument to ask the sources about for a listing: its underlying, or
/// for a root the nearest active contract on the market.
async fn instrument_for(pool: &PgPool, key: &LoadKey) -> sqlx::Result<Option<InstrumentRef>> {
    let id = match &key.subject {
        Subject::Underlying(id) => *id,
        Subject::Root(root) => {
            let front: Option<i64> = sqlx::query_scalar(
                "SELECT i.id FROM instrument_derivative d JOIN instrument i ON i.id = d.instrument_id \
                  WHERE d.underlying_symbol = $1 AND i.venue = $2 AND i.instrument_class = 'FUTURE' AND i.status = 'ACTIVE' \
                  ORDER BY d.expiry_date LIMIT 1",
            )
            .bind(root)
            .bind(&key.venue)
            .fetch_optional(pool)
            .await?;
            let Some(id) = front else { return Ok(None) };
            id
        }
    };
    crate::bars::instrument(pool, id).await
}

/// Reload every listing worth refreshing. Each waits for its load before the
/// next starts, so the refresh holds at most one of the shared load permits.
/// Returns how many loads ran and how many listings had an unreadable instrument.
/// `Err` when the listing or market list cannot be read.
async fn refresh_once(state: &AppState) -> Result<(usize, usize), String> {
    let rows = match listings_to_refresh(state.pool()).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "contract refresh: listings unreadable");
            return Err(format!("listings unreadable: {e}"));
        }
    };
    let markets = match derivative_markets::load(state.pool()).await {
        Ok(markets) => markets,
        Err(e) => {
            tracing::error!(error = %e, "contract refresh: markets unreadable");
            return Err(format!("markets unreadable: {e}"));
        }
    };
    let (mut refreshed, mut failed) = (0, 0);
    tracing::info!(listings = rows.len(), "contract refresh");
    for (underlying_id, future_root, venue, kind) in rows {
        let Some(market) = markets.iter().find(|m| m.venue == venue && Some(tag_of(m.kind)) == parse_kind(&kind)) else {
            continue;
        };
        let subject = match (underlying_id, future_root) {
            (Some(id), _) => Subject::Underlying(id),
            (None, Some(root)) => Subject::Root(root),
            (None, None) => continue, // the CHECK forbids it
        };
        let key = LoadKey { subject, venue, kind: tag_of(market.kind) };
        let inst = match instrument_for(state.pool(), &key).await {
            Ok(Some(inst)) => inst,
            Ok(None) => continue,
            Err(e) => {
                tracing::error!(error = %e, "contract refresh: instrument unreadable");
                failed += 1;
                continue;
            }
        };
        if let (_, Some(handle)) = start_load(state, key, inst, market.clone()) {
            let _ = handle.await;
            refreshed += 1;
        }
    }
    Ok((refreshed, failed))
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "contract_refresh",
    title: "Contract refresh",
    description: "Reloads the contract lists of viewed or held underlyings.",
    schedule: Schedule::Daily { hour: REFRESH_AT.0, minute: REFRESH_AT.1 },
};

fn pass_of(result: Result<(usize, usize), String>) -> Pass {
    match result {
        Ok((refreshed, 0)) => Pass::done(format!("{refreshed} listings refreshed")),
        Ok((refreshed, failed)) => Pass::done(format!("{refreshed} listings refreshed, {failed} failed")),
        Err(e) => Pass::failed(e),
    }
}

/// Background task: refresh viewed and held listings daily at 02:00 UTC, forever.
pub async fn run_daily_refresh(state: AppState) {
    use crate::jobs::schedule::{at, daily, Outcome, Retry};
    registry::register(&JOB);
    daily("contract refresh", at(REFRESH_AT.0, REFRESH_AT.1), Retry::NONE, |_| async {
        registry::run(JOB.name, || async { pass_of(refresh_once(&state).await) }).await;
        Outcome::Done
    })
    .await;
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
            provider_symbol: None,
            provider_exchange: None,
            tick_size: None,
            expires_at: None,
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
        kinds: &'static [ContractKindTag],
        answer: Answer,
        delay: Duration,
        calls: AtomicUsize,
    }

    impl Fake {
        fn new(product: &'static str, answer: Answer) -> Arc<Fake> {
            Arc::new(Fake { product, kinds: &[ContractKindTag::Options], answer, delay: Duration::ZERO, calls: AtomicUsize::new(0) })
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
            self.kinds
        }
        fn lists(&self, _: &str, kind: ContractKindTag) -> bool {
            self.kinds.contains(&kind)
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

    /// The tests share one database. A refresh reloads every recent listing,
    /// so it takes this for writing and every other test for reading.
    static LISTINGS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

    fn opra_key(id: i64) -> LoadKey {
        LoadKey { subject: Subject::Underlying(id), venue: "OPRA".to_string(), kind: ContractKindTag::Options }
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

    /// What the tab does on open: `POST .../load` for one market and kind.
    async fn post_load(state: &AppState, id: i64, venue: &str, kind: &str) -> Uuid {
        let (status, Json(started)) = load_derivatives(State(state.clone()), Path((id, venue.to_string(), kind.to_string())))
            .await
            .unwrap_or_else(|e| panic!("load refused: {}", e.message));
        assert_eq!(status, StatusCode::ACCEPTED);
        started.job_id
    }

    async fn opra_entry(state: &AppState, id: i64) -> DerivativesEntry {
        let entries = derivatives_of(state, id).await.unwrap().expect("instrument exists");
        entries.into_iter().find(|e| e.venue == "OPRA" && e.kind == "options").expect("OPRA options entry")
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn empty_answer_is_cached_as_not_listed() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let source = Fake::new("FAKE_EMPTY", Answer::Contracts(vec![]));
        let state = state(&pool, &["FAKE_EMPTY"], vec![source.clone()]);

        // No listing yet: the GET only says so and starts nothing (a header pick is no probe).
        let first = opra_entry(&state, u.id).await;
        assert_eq!(first.status, ListingStatus::NotLoaded);
        assert!(!state.derivative_loads().running(&opra_key(u.id)));
        assert_eq!(source.calls(), 0);

        // The tab opens: the POST starts the load (this fake answers at once, so no
        // `loading` is asserted here; the futures test below sees one).
        post_load(&state, u.id, "OPRA", "options").await;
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
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let down = Fake::new("FAKE_DOWN", Answer::Fail("not connected"));
        let up = Fake::new("FAKE_UP", Answer::Contracts(vec![option(&u.symbol, OptionKind::Call, 100.0)]));
        let state = state(&pool, &["FAKE_DOWN", "FAKE_UP"], vec![down.clone(), up.clone()]);

        // A errs, B answers: ready via B.
        let market = opra_market(&pool).await;
        let (_, handle) = start_load(&state, opra_key(u.id), u.clone(), market.clone());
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

        // Both err on a listing never loaded: failed, with the last error.
        let v = equity(&pool).await;
        let other = Fake::new("FAKE_OTHER", Answer::Fail("rate limited"));
        let state = self::state(&pool, &["FAKE_DOWN", "FAKE_OTHER"], vec![down.clone(), other]);
        let (_, handle) = start_load(&state, opra_key(v.id), v.clone(), market);
        handle.expect("a new load").await.unwrap();
        let entry = opra_entry(&state, v.id).await;
        assert_eq!(entry.status, ListingStatus::Failed);
        assert_eq!(entry.error.as_deref(), Some("rate limited"));

        cleanup(&pool, u.id).await;
        cleanup(&pool, v.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn refresh_failure_keeps_a_ready_listing() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let market = opra_market(&pool).await;
        let up = Fake::new("FAKE_UP", Answer::Contracts(vec![option(&u.symbol, OptionKind::Call, 100.0)]));
        let state = state(&pool, &["FAKE_UP"], vec![up]);
        let (_, handle) = start_load(&state, opra_key(u.id), u.clone(), market.clone());
        handle.unwrap().await.unwrap();

        // The next reload fails: the chain stays ready, from the same product, with the error noted.
        let down = Fake::new("FAKE_DOWN", Answer::Fail("not connected"));
        let state = self::state(&pool, &["FAKE_DOWN"], vec![down]);
        let (_, handle) = start_load(&state, opra_key(u.id), u.clone(), market);
        handle.unwrap().await.unwrap();
        let entry = opra_entry(&state, u.id).await;
        assert_eq!(entry.status, ListingStatus::Ready);
        assert_eq!(entry.error.as_deref(), Some("not connected"));
        assert_eq!(entry.expiries, vec![expiry()]);
        let product: Option<String> = sqlx::query_scalar(
            "SELECT product FROM derivative_listing WHERE underlying_id = $1 AND venue = 'OPRA' AND kind = 'options'",
        )
        .bind(u.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(product.as_deref(), Some("FAKE_UP"));

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn spx_and_spxw_chains_are_separate() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let weekly_root = format!("{}W", u.symbol);
        let mut weekly = option(&u.symbol, OptionKind::Call, 100.0);
        weekly.option_root = Some(weekly_root.clone());
        let contracts = vec![option(&u.symbol, OptionKind::Call, 100.0), weekly, option(&u.symbol, OptionKind::Put, 100.0)];
        let state = state(&pool, &["FAKE_CHAIN"], vec![Fake::new("FAKE_CHAIN", Answer::Contracts(contracts))]);
        let (_, handle) = start_load(&state, opra_key(u.id), u.clone(), opra_market(&pool).await);
        handle.unwrap().await.unwrap();

        let entry = opra_entry(&state, u.id).await;
        assert_eq!(entry.roots, vec![u.symbol.clone(), weekly_root.clone()]);

        // Default: the root named like the underlying, call and put both its own.
        let monthly = chain_for(&pool, u.id, "OPRA", expiry(), None).await.unwrap().unwrap();
        assert_eq!(monthly.len(), 1);
        assert!(monthly[0].call.as_ref().unwrap().symbol.starts_with(&format!("{}2", u.symbol)));
        assert!(monthly[0].put.is_some());
        // The weekly root: its own call, no put.
        let weekly = chain_for(&pool, u.id, "OPRA", expiry(), Some(&weekly_root)).await.unwrap().unwrap();
        assert_eq!(weekly.len(), 1);
        assert!(weekly[0].call.as_ref().unwrap().symbol.starts_with(&weekly_root));
        assert!(weekly[0].put.is_none());
        // Unknown instrument: None (404).
        assert!(chain_for(&pool, -1, "OPRA", expiry(), None).await.unwrap().is_none());

        cleanup(&pool, u.id).await;
    }

    /// A futures venue with root `code` and two contracts of it (H7, M7).
    async fn futures_root(pool: &PgPool) -> (String, i64, i64) {
        let code = format!("T{}", &Uuid::new_v4().simple().to_string()[..7]).to_uppercase();
        sqlx::query("INSERT INTO public.venue (code, name) VALUES ($1, 'Test Futures Exchange')")
            .bind(&code).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO public.future_root (code, venue, name, asset_class, currency, broker_symbol, \
                                             broker_exchange, contract_months, roll_offset_days, roll_warn_days) \
             VALUES ($1, $1, 'Test root', 'INDEX', 'USD', $1, 'TEST', 'HMUZ', 8, 3)")
            .bind(&code).execute(pool).await.unwrap();
        let mut ids = vec![];
        for (month, expiry) in [("H7", "2027-03-19"), ("M7", "2027-06-18")] {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
                 VALUES ($1 || $2, $1, $1 || $2, 'INDEX', 'FUTURE', 'USD', 'ACTIVE', 2, 0.25) RETURNING id",
            )
            .bind(&code).bind(month).fetch_one(pool).await.unwrap();
            sqlx::query("INSERT INTO public.instrument_derivative (instrument_id, underlying_symbol, expiry_date) VALUES ($1, $2, $3::date)")
                .bind(id).bind(&code).bind(expiry).execute(pool).await.unwrap();
            ids.push(id);
        }
        (code, ids[0], ids[1])
    }

    async fn drop_futures_root(pool: &PgPool, code: &str) {
        sqlx::query("DELETE FROM public.derivative_listing WHERE future_root = $1 OR venue = $1").bind(code).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM public.instrument WHERE venue = $1").bind(code).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM public.future_root WHERE code = $1").bind(code).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM public.venue WHERE code = $1").bind(code).execute(pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn picking_two_months_of_one_root_shares_one_load() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        let (code, h7, m7) = futures_root(&pool).await;
        let source = Arc::new(Fake {
            product: "FAKE_FUT",
            kinds: &[ContractKindTag::Futures],
            answer: Answer::Contracts(vec![]),
            delay: Duration::from_millis(300),
            calls: AtomicUsize::new(0),
        });
        let state = crate::handlers::tests::test_app_state(pool.clone());
        state.venue_policy().set(VenuePolicy::from_rows(&[(code.as_str(), "FAKE_FUT", 0, true)]));
        state.contract_sources().set(source.clone());
        let futures_entry = |entries: Vec<DerivativesEntry>| entries.into_iter().find(|e| e.kind == "futures").unwrap();

        // A pick alone loads nothing.
        assert_eq!(futures_entry(derivatives_of(&state, h7).await.unwrap().unwrap()).status, ListingStatus::NotLoaded);
        assert_eq!(source.calls(), 0);
        // The tab opens on H7, then on M7 while H7's load runs: one load for the root.
        let first = post_load(&state, h7, &code, "futures").await;
        assert_eq!(futures_entry(derivatives_of(&state, m7).await.unwrap().unwrap()).status, ListingStatus::Loading);
        assert_eq!(post_load(&state, m7, &code, "futures").await, first, "the running job is shared");
        let key = LoadKey { subject: Subject::Root(code.clone()), venue: code.clone(), kind: ContractKindTag::Futures };
        settle(&state, &key).await;
        assert_eq!(source.calls(), 1);
        // One listing, on the root; both months read it.
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM derivative_listing WHERE venue = $1 AND kind = 'futures'")
            .bind(&code).fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 1);
        let root: Option<String> = sqlx::query_scalar("SELECT future_root FROM derivative_listing WHERE venue = $1 AND kind = 'futures'")
            .bind(&code).fetch_one(&pool).await.unwrap();
        assert_eq!(root.as_deref(), Some(code.as_str()));
        assert_eq!(futures_entry(derivatives_of(&state, m7).await.unwrap().unwrap()).status, ListingStatus::NotListed);
        assert_eq!(source.calls(), 1);

        drop_futures_root(&pool, &code).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn no_capable_product_is_no_source() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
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
    async fn options_on_futures_with_only_ibkr_is_no_source() {
        use gateway::connectors::ibkr_tws::contracts::IbkrContracts;
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        // A root of its own on XCME (so its venue derives the XCME options market) and one contract.
        let code = format!("T{}", &Uuid::new_v4().simple().to_string()[..7]).to_uppercase();
        sqlx::query(
            "INSERT INTO public.future_root (code, venue, name, asset_class, currency, broker_symbol, \
                                             broker_exchange, contract_months, roll_offset_days, roll_warn_days) \
             VALUES ($1, 'XCME', 'Test root', 'INDEX', 'USD', $1, 'CME', 'HMUZ', 8, 3)")
            .bind(&code).execute(&pool).await.unwrap();
        let contract: i64 = sqlx::query_scalar(
            "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1 || 'H7', 'XCME', $1 || 'H7', 'INDEX', 'FUTURE', 'USD', 'ACTIVE', 2, 0.25) RETURNING id")
            .bind(&code).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO public.instrument_derivative (instrument_id, underlying_symbol, expiry_date) VALUES ($1, $2, '2027-03-19')")
            .bind(contract).bind(&code).execute(&pool).await.unwrap();
        let state = crate::handlers::tests::test_app_state(pool.clone());
        state.venue_policy().set(VenuePolicy::from_rows(&[("XCME", "IBKR_TWS", 0, true)]));
        state.contract_sources().set(Arc::new(IbkrContracts::new(Arc::new(|| None))));

        let entries = derivatives_of(&state, contract).await.unwrap().unwrap();
        let entry = |kind: &str| entries.iter().find(|e| e.venue == "XCME" && e.kind == kind).unwrap_or_else(|| panic!("XCME {kind} entry"));
        // IBKR lists XCME futures, but not options on them.
        assert_eq!(entry("futures").status, ListingStatus::NotLoaded);
        assert_eq!(entry("options").status, ListingStatus::NoSource);
        assert!(entry("options").relay.is_none());

        sqlx::query("DELETE FROM public.instrument WHERE id = $1").bind(contract).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM public.future_root WHERE code = $1").bind(&code).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn concurrent_loads_share_one_job() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let slow = Arc::new(Fake {
            product: "FAKE_SLOW",
            kinds: &[ContractKindTag::Options],
            answer: Answer::Contracts(vec![]),
            delay: Duration::from_millis(300),
            calls: AtomicUsize::new(0),
        });
        let state = state(&pool, &["FAKE_SLOW"], vec![slow.clone()]);
        let market = opra_market(&pool).await;

        let (first, handle) = start_load(&state, opra_key(u.id), u.clone(), market.clone());
        let (second, again) = start_load(&state, opra_key(u.id), u.clone(), market);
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
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let contracts = vec![
            option(&u.symbol, OptionKind::Call, 100.0),
            option(&u.symbol, OptionKind::Put, 100.0),
            option(&u.symbol, OptionKind::Call, 105.0),
            option(&u.symbol, OptionKind::Put, 95.0),
        ];
        let source = Fake::new("FAKE_CHAIN", Answer::Contracts(contracts));
        let state = state(&pool, &["FAKE_CHAIN"], vec![source]);
        let (_, handle) = start_load(&state, opra_key(u.id), u.clone(), opra_market(&pool).await);
        handle.unwrap().await.unwrap();

        let rows: Vec<ChainRow> = option_chain(&pool, u.id, "OPRA", expiry(), None).await.unwrap();
        let strikes: Vec<f64> = rows.iter().map(|r| r.strike).collect();
        assert_eq!(strikes, vec![95.0, 100.0, 105.0]);
        assert!(rows[0].call.is_none() && rows[0].put.is_some());
        let atm = &rows[1];
        assert!(atm.call.as_ref().unwrap().symbol.ends_with("C00100000"));
        assert!(atm.put.as_ref().unwrap().symbol.ends_with("P00100000"));
        assert!(rows[2].call.is_some() && rows[2].put.is_none());
        // Another expiry has no rows.
        assert!(option_chain(&pool, u.id, "OPRA", expiry().succ_opt().unwrap(), None).await.unwrap().is_empty());

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn figures_name_the_class_and_a_set_dividend_yield() {
        let pool = test_pool().await;
        let u = equity(&pool).await;
        let state = state(&pool, &[], vec![]);
        let Json(f) = get_figures(State(state.clone()), Path(u.id)).await.unwrap();
        assert_eq!((f.instrument_class.as_str(), f.dividend_yield, f.funding.len()), ("SPOT", None, 0), "0 means not set");
        crate::admin::set_dividend_yield(State(state.clone()), Path(u.id), Json(crate::admin::DividendYieldUpdate { dividend_yield: 0.013 }))
            .await
            .unwrap();
        let Json(f) = get_figures(State(state.clone()), Path(u.id)).await.unwrap();
        assert_eq!(f.dividend_yield, Some(0.013));
        assert_eq!(get_figures(State(state), Path(-1)).await.unwrap_err().status, StatusCode::NOT_FOUND);
        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn the_model_reads_the_dividend_yield_and_the_new_york_close() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
        let u = equity(&pool).await;
        let contracts = vec![option(&u.symbol, OptionKind::Call, 100.0), option(&u.symbol, OptionKind::Put, 95.0)];
        let state = state(&pool, &["FAKE_MODEL"], vec![Fake::new("FAKE_MODEL", Answer::Contracts(contracts))]);
        let (_, handle) = start_load(&state, opra_key(u.id), u.clone(), opra_market(&pool).await);
        handle.unwrap().await.unwrap();

        let status = crate::admin::set_dividend_yield(
            State(state.clone()),
            Path(u.id),
            Json(crate::admin::DividendYieldUpdate { dividend_yield: 0.013 }),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        let refused = crate::admin::set_dividend_yield(State(state.clone()), Path(u.id), Json(crate::admin::DividendYieldUpdate { dividend_yield: 1.5 })).await;
        assert_eq!(refused.unwrap_err().status(), StatusCode::UNPROCESSABLE_ENTITY);

        let Json(inputs) = get_option_model(State(state.clone()), Path(u.id), Query(ModelParams { venue: "OPRA".into(), expiry: expiry() }))
            .await
            .unwrap();
        assert_eq!(inputs.dividend_yield, 0.013);
        // No venue instant stored: 16:00 New York, which is 21:00 UTC in January.
        assert_eq!(inputs.expires_at, "2027-01-15T21:00:00Z".parse::<DateTime<Utc>>().unwrap());

        let rows = option_chain(&pool, u.id, "OPRA", expiry(), None).await.unwrap();
        let call = rows.iter().find_map(|r| r.call.as_ref()).unwrap().instrument_id;
        let put = rows.iter().find_map(|r| r.put.as_ref()).unwrap().instrument_id;
        let terms = crate::market_stream::contract_terms(&pool, &[call, put, u.id]).await;
        assert_eq!(terms.len(), 2, "the underlying itself has no terms");
        let c = terms[&call];
        assert_eq!((c.kind, c.strike, c.underlying_id, c.div), (risk::options::OptionKind::Call, 100.0, u.id, 0.013));
        assert_eq!(c.expires_at, inputs.expires_at);
        assert_eq!(terms[&put].kind, risk::options::OptionKind::Put);

        cleanup(&pool, u.id).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn refresh_covers_listings_viewed_in_the_last_week() {
        let pool = test_pool().await;
        let _listings = LISTINGS.read().await;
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
        let due: Vec<i64> = listings_to_refresh(&pool).await.unwrap().into_iter().filter_map(|r| r.0).collect();
        assert!(due.contains(&recent.id));
        assert!(!due.contains(&stale.id), "not viewed for 8 days and not held");

        // A GET marks the listing viewed again.
        let state = state(&pool, &[], vec![]);
        derivatives_of(&state, stale.id).await.unwrap();
        let due: Vec<i64> = listings_to_refresh(&pool).await.unwrap().into_iter().filter_map(|r| r.0).collect();
        assert!(due.contains(&stale.id));

        cleanup(&pool, recent.id).await;
        cleanup(&pool, stale.id).await;
    }

    #[test]
    fn contract_refresh_pass_maps_to_done_failed() {
        assert_eq!(pass_of(Ok((7, 0))), Pass::done("7 listings refreshed"));
        assert_eq!(pass_of(Ok((0, 0))), Pass::done("0 listings refreshed"));
        assert_eq!(pass_of(Ok((5, 2))), Pass::done("5 listings refreshed, 2 failed"));
        assert_eq!(pass_of(Err("listings unreadable: x".into())), Pass::failed("listings unreadable: x"));
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn refresh_once_counts_listings() {
        let pool = test_pool().await;
        // It reloads every recent listing, other tests' too: run it alone.
        let _listings = LISTINGS.write().await;
        let u = equity(&pool).await;
        sqlx::query("INSERT INTO derivative_listing (underlying_id, venue, kind, status, viewed_at) VALUES ($1, 'OPRA', 'options', 'ready', now())")
            .bind(u.id)
            .execute(&pool)
            .await
            .unwrap();
        let up = Fake::new("FAKE_UP", Answer::Contracts(vec![option(&u.symbol, OptionKind::Call, 100.0)]));
        let state = state(&pool, &["FAKE_UP"], vec![up]);
        // Other tests may leave listings too, so the count is a lower bound.
        let (refreshed, _) = refresh_once(&state).await.unwrap();
        assert!(refreshed >= 1, "{refreshed}");
        cleanup(&pool, u.id).await;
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
