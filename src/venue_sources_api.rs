//! Admin API for the per-venue data sources (the cockpit's Data feeds board):
//! one row per venue with listings, its products in policy order with a
//! status each, saving a venue's order, and explaining which product prices
//! one instrument.
//!
//! The policy itself is `venue_sources` (table `venue_source`); the product
//! registry is `gateway::md::products`. Statuses come from stream health, the
//! product's kind, the marks and the IBKR line book; see [`status_of`].

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, put},
    Json, Router,
};
use dataprovider::InstrumentRef;
use gateway::connectors::ibkr_tws::feed::{unsubscribed_reason, LINE_LIMIT_REASON, SOURCE_CODE as IBKR_TWS};
use gateway::md::contracts::{ContractKindTag, ContractSource};
use gateway::md::plans::Level;
use gateway::md::products::{products, Product, ProductKind};
use gateway::stream_health::{StreamHealth, StreamKind, StreamState};
use serde::{Deserialize, Serialize};

use crate::admin::{map_db_error, AdminError};
use crate::app_state::AppState;
use crate::data_plans::Evidence;
use crate::derivative_markets::{DerivativeMarket, MarketKind};
use crate::marks::Mark;
use crate::valuation::Valuation;
use crate::venue_sources::VenuePolicy;

/// The routes, for the admin router (which adds the admin layer).
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/venue-sources", get(list_venue_sources))
        .route("/admin/venue-sources/check", get(check_instrument))
        .route("/admin/venue-sources/:venue", put(save_venue_sources))
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// A product's state for one venue, as the board shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    Live,
    Delayed,
    Down,
    /// A public feed that is not running.
    Off,
    /// Needs a connection or credential that does not exist.
    NotSetUp,
    /// The provider refused the venue's held listings (IBKR 354 and the like).
    NotSubscribed,
    /// Its stream will not retry until credentials or configuration change.
    Stopped,
    /// Prices another market than the venue; never used for a mark.
    DifferentMarket,
}

impl SourceStatus {
    /// Can price right now.
    pub fn usable(self) -> bool {
        matches!(self, SourceStatus::Live | SourceStatus::Delayed)
    }

    fn text(self) -> &'static str {
        match self {
            SourceStatus::Live => "live",
            SourceStatus::Delayed => "delayed",
            SourceStatus::Down => "down",
            SourceStatus::Off => "off",
            SourceStatus::NotSetUp => "not set up",
            SourceStatus::NotSubscribed => "not subscribed",
            SourceStatus::Stopped => "stopped",
            SourceStatus::DifferentMarket => "different market",
        }
    }
}

/// What kind of source a product is for its venues.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    OwnFeed,
    BrokerRelay,
    Vendor,
    DifferentMarket,
}

impl From<ProductKind> for SourceKind {
    fn from(k: ProductKind) -> Self {
        match k {
            ProductKind::OwnFeed => SourceKind::OwnFeed,
            ProductKind::BrokerRelay => SourceKind::BrokerRelay,
            ProductKind::Vendor => SourceKind::Vendor,
            ProductKind::DifferentMarket => SourceKind::DifferentMarket,
        }
    }
}

/// One venue's row on the board.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VenueSources {
    /// The venue code (`instrument.venue`, a MIC or a crypto venue code).
    pub venue: String,
    /// The venue's name, or its code when the venue table has none.
    pub label: String,
    /// Active or held listings on the venue.
    pub listings: u32,
    /// Listings with an open position.
    pub listings_held: u32,
    /// Only the venue's own feed can price it (crypto venues).
    pub exclusive: bool,
    /// The products covering the venue, in policy order.
    pub products: Vec<VenueProduct>,
    /// The derivatives markets on this venue (empty for a plain venue). The
    /// first enabled product listing a market's kind is its contract source.
    pub contract_markets: Vec<ContractMarket>,
}

/// A derivatives market on a venue, as the board names it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ContractMarket {
    /// `options` or `futures`.
    pub kind: String,
    pub label: String,
}

/// One product (chip) on a venue's row.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VenueProduct {
    pub code: String,
    pub provider: String,
    pub label: String,
    pub kind: SourceKind,
    pub status: SourceStatus,
    /// The venue's active or held listings this product can price.
    pub covers: u32,
    /// 1 = used first. Null when it does not rank for the venue (disabled,
    /// a different market, or no policy row yet).
    pub rank: Option<u32>,
    pub enabled: bool,
    /// This OMS version has a quote or close source for it. False: listed
    /// only (e.g. a Databento dataset with no feed yet); it cannot be used.
    pub available: bool,
    /// What the connections are entitled to for this product on this venue
    /// (null = nothing known). Changes the status and kind shown, never the ranking.
    pub plan: Option<PlanInfo>,
    /// Why the status is what it is, or what to do about it.
    pub note: Option<String>,
    /// The contract kinds (`options`, `futures`) it lists for this venue's
    /// derivatives markets; empty when it lists none here.
    pub contracts: Vec<String>,
}

/// What a product is entitled to on a venue, and where that is known from.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PlanInfo {
    /// The connector's plan name, or the level in words ("real-time",
    /// "delayed", "other market", "not subscribed").
    pub label: String,
    /// "detected" | "observed" | "manual".
    pub source: String,
    pub checked_at: chrono::DateTime<chrono::Utc>,
}

/// The plan shown for `e`: the product's connector's plan label when `e` names
/// one of its plans, else the level in words.
pub(crate) fn plan_info(product: &str, e: &Evidence) -> PlanInfo {
    let (plans, _) = crate::data_plans::plans_of(product);
    let named = e.plan.as_deref().and_then(|id| plans.iter().find(|p| p.id == id)).map(|p| p.label);
    let label = named.unwrap_or(match e.level {
        Level::Realtime => "real-time",
        Level::Delayed => "delayed",
        Level::OtherMarket => "other market",
        Level::None => "not subscribed",
    });
    PlanInfo { label: label.into(), source: e.source.as_str().into(), checked_at: e.at }
}

/// The kind shown for a product: what it is entitled to overrides its static
/// kind. Display only; ranking and pricing use the static kind.
pub(crate) fn displayed_kind(kind: ProductKind, level: Option<Level>) -> ProductKind {
    match (kind, level) {
        (_, Some(Level::OtherMarket)) => ProductKind::DifferentMarket,
        (ProductKind::DifferentMarket, Some(Level::Realtime | Level::Delayed)) => ProductKind::BrokerRelay,
        (k, _) => k,
    }
}

/// A venue's new order: every product covering the venue, best first.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SaveVenueSources {
    pub order: Vec<String>,
    /// Products of `order` to keep but not use.
    #[serde(default)]
    pub disabled: Vec<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CheckQuery {
    /// The listing's symbol (`instrument.symbol`), e.g. `ESZ6`.
    pub symbol: String,
    /// The listing's venue; needed when the symbol trades on several.
    pub venue: Option<String>,
}

/// Which product prices one listing, which would take over, and why the
/// others do not.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SourceCheck {
    pub listing: CheckedListing,
    /// The first usable product in the venue's order; null = none can price it.
    pub winner: Option<CheckedProduct>,
    /// Usable products after the winner, in order.
    pub backups: Vec<CheckedProduct>,
    pub skipped: Vec<SkippedProduct>,
    /// How the listing is valued right now (null if pricing is unavailable).
    pub pricing: Option<CheckPricing>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CheckedListing {
    pub instrument_id: i64,
    pub symbol: String,
    pub name: Option<String>,
    pub venue: String,
    pub instrument_class: Option<String>,
    pub held: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct CheckedProduct {
    pub code: String,
    pub label: String,
    pub status: SourceStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct SkippedProduct {
    pub code: String,
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CheckPricing {
    pub price: Option<f64>,
    /// "mid" | "last" | "close"; null without a price.
    pub step: Option<String>,
    /// Priced at the session's last mark after the close (step "last").
    pub at_close: bool,
    pub source: Option<String>,
    pub delayed: bool,
    pub no_price_reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

/// What [`status_of`] decides from.
#[derive(Debug, Clone, Default)]
pub(crate) struct StatusInputs<'a> {
    pub kind: Option<ProductKind>,
    /// The build has a quote feed for the product.
    pub quotes: bool,
    /// Runs without any connection or credential (a connector's public feed).
    pub public: bool,
    /// The product's feed stream, if one runs: its state and reason.
    pub stream: Option<(StreamState, Option<&'a str>)>,
    /// Held listings of the venue the product covers.
    pub held_covered: usize,
    /// Why each of those has no line, one entry per listing without one.
    pub refusals: Vec<String>,
    /// The product's latest quote for the venue was delayed data.
    pub latest_delayed: bool,
    /// What the connections are entitled to, with the evidence's reason.
    pub entitlement: Option<(Level, String)>,
}

/// A product's status for a venue. First match wins:
///
/// 0. An entitlement of `other_market` is `different_market`; `none` is
///    `not_subscribed` (note: the evidence's reason). An entitlement of
///    `delayed` turns `live` into `delayed` before any quote arrives.
///
/// 1. `different_market` — the product prices another market (its kind).
/// 2. `not_set_up` — the build has no quote feed for it, or it needs a
///    connection or credential and no feed stream runs for it.
/// 3. `off` — a public feed with no stream (not started).
/// 4. `stopped` — its stream will not retry until credentials or configuration
///    change (note: the reason); `down` — its stream is connecting or down
///    (note: the reason).
/// 5. `not_subscribed` — every held listing it covers was refused by the
///    provider for a reason other than the line limit (IBKR 354, 10168, …).
/// 6. `delayed` — its latest quote for the venue was delayed data.
/// 7. `live`.
///
/// Some (not all) held listings without a line add a note to `live`/`delayed`.
pub(crate) fn status_of(i: &StatusInputs, p: Option<&Product>) -> (SourceStatus, Option<String>) {
    let why = |reason: &String| (!reason.is_empty()).then(|| reason.clone());
    match &i.entitlement {
        Some((Level::OtherMarket, reason)) => return (SourceStatus::DifferentMarket, why(reason)),
        Some((Level::None, reason)) => return (SourceStatus::NotSubscribed, why(reason)),
        _ => {}
    }
    if i.kind == Some(ProductKind::DifferentMarket) {
        return (SourceStatus::DifferentMarket, Some("Prices a different market than this venue: never used for its marks or closes.".into()));
    }
    if !i.quotes {
        return (SourceStatus::NotSetUp, Some("Listed only: this OMS version has no feed for this product yet.".into()));
    }
    let Some((state, reason)) = i.stream else {
        if i.public {
            return (SourceStatus::Off, Some("Public feed, not running.".into()));
        }
        return (SourceStatus::NotSetUp, Some(setup_hint(p)));
    };
    match state {
        StreamState::Live => {}
        StreamState::Connecting => return (SourceStatus::Down, Some(reason.unwrap_or("connecting").to_string())),
        StreamState::Down => return (SourceStatus::Down, Some(reason.unwrap_or("down").to_string())),
        StreamState::Stopped => return (SourceStatus::Stopped, Some(reason.unwrap_or("stopped").to_string())),
    }
    let not_subscribed = |r: &String| r != LINE_LIMIT_REASON;
    if i.held_covered > 0 && i.refusals.len() >= i.held_covered && i.refusals.iter().all(not_subscribed) {
        return (SourceStatus::NotSubscribed, i.refusals.first().cloned());
    }
    let partial = (!i.refusals.is_empty()).then(|| {
        format!("{} of {} held listings have no line: {}", i.refusals.len(), i.held_covered, i.refusals[0])
    });
    let entitled_delayed = matches!(i.entitlement, Some((Level::Delayed, _)));
    if i.latest_delayed || entitled_delayed {
        let note = partial.unwrap_or_else(|| "Delayed data: the account has no real-time subscription for this venue.".into());
        return (SourceStatus::Delayed, Some(note));
    }
    (SourceStatus::Live, partial)
}

/// Why a chip prices nothing: a product (not a different market) with no
/// listing on the venue it can price says so, before any other note.
fn covers_note(status: SourceStatus, covers: u32, note: Option<String>) -> Option<String> {
    if covers > 0 || status == SourceStatus::DifferentMarket {
        return note;
    }
    Some(match note {
        Some(n) => format!("{NO_LISTINGS}; {n}"),
        None => NO_LISTINGS.to_string(),
    })
}

const NO_LISTINGS: &str = "no listings it can price";

fn setup_hint(p: Option<&Product>) -> String {
    match p.map(|p| p.code) {
        Some(IBKR_TWS) => "Add an IBKR (TWS) broker connection to use it.".into(),
        Some("DATABENTO" | gateway::md::equs::SOURCE_CODE) => "Add a Databento API key to use it.".into(),
        Some("ALPACA") => "Add an Alpaca broker connection to use it.".into(),
        Some(_) => format!("Set up a {} connection to use it.", p.map(|p| p.provider).unwrap_or_default()),
        None => "Not available in this build.".into(),
    }
}

/// A connector's public feed: runs for the life of the process, no setup.
fn is_public(code: &str) -> bool {
    gateway::connectors::all().iter().any(|c| c.manifest().code == code && c.public_feed().is_some())
}

/// The product's feed stream: the healthiest one if several report.
fn stream_of<'a>(health: &'a [StreamHealth], code: &str) -> Option<&'a StreamHealth> {
    let order = |s: StreamState| match s {
        StreamState::Live => 0,
        StreamState::Connecting => 1,
        StreamState::Down => 2,
        StreamState::Stopped => 3,
    };
    health
        .iter()
        .filter(|h| h.kind == StreamKind::Feed && h.broker_code == code)
        .min_by_key(|h| order(h.state))
}

// ---------------------------------------------------------------------------
// Coverage
// ---------------------------------------------------------------------------

/// What coverage depends on for one listing (or a group of alike listings).
struct ListingFacts<'a> {
    symbol: Option<&'a str>,
    venue: &'a str,
    instrument_class: Option<&'a str>,
    asset_class: Option<&'a str>,
    /// Has an IBKR TWS contract (a conId in `broker_instrument`).
    ibkr: bool,
}

/// Whether `p` can price the listing: it relays the venue, and its feed takes
/// the listing (IBKR: a known conId; a feed with symbology: its candidates, and
/// the symbol when one is given).
fn product_covers(p: &Product, l: &ListingFacts) -> bool {
    if !p.covers.venue(l.venue) {
        return false;
    }
    if p.code == IBKR_TWS {
        return l.ibkr;
    }
    let Some(feed) = crate::feeds::by_code(p.code) else { return true };
    let inst = InstrumentRef {
        id: 0,
        symbol: l.symbol.unwrap_or_default().to_string(),
        instrument_class: l.instrument_class.map(str::to_string),
        asset_class: l.asset_class.map(str::to_string),
        venue: Some(l.venue.to_string()),
    };
    match l.symbol {
        Some(_) => dataprovider::covers(feed, &inst),
        None => feed.candidates().matches(&inst),
    }
}

/// Alike listings of a venue, counted.
#[derive(sqlx::FromRow)]
struct Group {
    venue: String,
    instrument_class: Option<String>,
    asset_class: Option<String>,
    listings: i64,
    held: i64,
    ibkr: i64,
}

/// One listing, with what coverage and the check need.
#[derive(sqlx::FromRow, Clone)]
struct Listing {
    id: i64,
    symbol: String,
    name: Option<String>,
    venue: String,
    instrument_class: Option<String>,
    asset_class: Option<String>,
    held: bool,
    ibkr: bool,
}

impl Listing {
    fn facts(&self) -> ListingFacts<'_> {
        ListingFacts {
            symbol: Some(&self.symbol),
            venue: &self.venue,
            instrument_class: self.instrument_class.as_deref(),
            asset_class: self.asset_class.as_deref(),
            ibkr: self.ibkr,
        }
    }
}

/// Listings = active instruments plus any held one; `position.instrument_id`
/// is the instrument id as text.
const LISTINGS: &str = "\
    WITH held AS (SELECT DISTINCT instrument_id FROM position WHERE net_qty <> 0), \
    listing AS ( \
        SELECT i.id, i.symbol, i.name, i.venue, i.instrument_class, i.asset_class, \
               (h.instrument_id IS NOT NULL) AS held, \
               EXISTS (SELECT 1 FROM broker_instrument bi \
                        WHERE bi.instrument_id = i.id AND bi.broker_code = 'IBKR_TWS' AND bi.native_id IS NOT NULL) AS ibkr \
          FROM instrument i LEFT JOIN held h ON h.instrument_id = i.id::text \
         WHERE i.status = 'ACTIVE' OR h.instrument_id IS NOT NULL) ";

async fn load_groups(pool: &sqlx::PgPool) -> Result<Vec<Group>, sqlx::Error> {
    sqlx::query_as(&format!(
        "{LISTINGS} SELECT venue, instrument_class, asset_class, count(*) AS listings, \
                count(*) FILTER (WHERE held) AS held, count(*) FILTER (WHERE ibkr) AS ibkr \
           FROM listing GROUP BY venue, instrument_class, asset_class ORDER BY venue"
    ))
    .fetch_all(pool)
    .await
}

async fn load_held(pool: &sqlx::PgPool) -> Result<Vec<Listing>, sqlx::Error> {
    sqlx::query_as(&format!("{LISTINGS} SELECT * FROM listing WHERE held"))
        .fetch_all(pool)
        .await
}

async fn venue_labels(pool: &sqlx::PgPool) -> Result<HashMap<String, String>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT code, name FROM venue").fetch_all(pool).await?;
    Ok(rows.into_iter().collect())
}

// ---------------------------------------------------------------------------
// The board
// ---------------------------------------------------------------------------

/// The products listed for `venue`: the policy's rows first (in order, known
/// products only), then covering products with no row yet (not enabled).
fn venue_products(policy: &VenuePolicy, venue: &str) -> Vec<(Product, bool, bool)> {
    let registry = products();
    let mut out: Vec<(Product, bool, bool)> = Vec::new();
    let mut seen = HashSet::new();
    for (code, enabled) in policy.order(venue) {
        if let Some(p) = registry.iter().find(|p| p.code == code) {
            seen.insert(p.code);
            out.push((p.clone(), enabled, true));
        }
    }
    for p in registry.iter().filter(|p| p.covers.venue(venue) && !seen.contains(p.code)) {
        out.push((p.clone(), false, false));
    }
    out
}

fn kind_name(kind: MarketKind) -> &'static str {
    match kind {
        MarketKind::Options => "options",
        MarketKind::Futures => "futures",
    }
}

/// The kinds `p` declares that the venue's `markets` list, in market order:
/// a product's contract list only matters where a market lists that kind.
/// When the product's contract source is registered (its connection is up),
/// it also decides per market, as the Options and Futures tabs do (IBKR lists
/// CME futures but not options on them). Without one the board can only go
/// by what the product declares.
fn listed_contracts(p: &Product, markets: &[&DerivativeMarket], source: Option<&dyn ContractSource>) -> Vec<String> {
    markets
        .iter()
        .filter(|m| {
            let tag = match m.kind {
                MarketKind::Options => ContractKindTag::Options,
                MarketKind::Futures => ContractKindTag::Futures,
            };
            p.contracts.contains(&tag) && source.is_none_or(|s| s.lists(&m.venue, tag))
        })
        .map(|m| kind_name(m.kind).to_string())
        .collect()
}

fn contract_markets(markets: &[&DerivativeMarket]) -> Vec<ContractMarket> {
    markets.iter().map(|m| ContractMarket { kind: kind_name(m.kind).into(), label: m.label.clone() }).collect()
}

/// The latest mark from `code` among `listings`: was it delayed data?
fn latest_delayed<'a>(marks: &HashMap<i64, Mark>, code: &str, listings: impl Iterator<Item = &'a Listing>) -> bool {
    listings
        .filter_map(|l| marks.get(&l.id))
        .filter(|m| m.source == code)
        .max_by_key(|m| m.ts)
        .is_some_and(|m| m.delayed)
}

/// Why the IBKR quote session has no line for a listing (only IBKR keeps a
/// line book).
fn refusal(code: &str, instrument_id: i64) -> Option<String> {
    (code == IBKR_TWS).then(|| unsubscribed_reason(instrument_id)).flatten()
}

/// The Data feeds board: one row per venue with active or held listings,
/// each with its products in policy order and their status.
#[utoipa::path(
    get, path = "/admin/venue-sources", tag = "admin",
    responses((status = 200, description = "OK", body = [VenueSources])),
    security(("bearer_token" = []))
)]
pub async fn list_venue_sources(State(state): State<AppState>) -> Result<Json<Vec<VenueSources>>, AdminError> {
    let pool = state.pool();
    let groups = load_groups(pool).await.map_err(map_db_error)?;
    let held = load_held(pool).await.map_err(map_db_error)?;
    let labels = venue_labels(pool).await.map_err(map_db_error)?;
    let policy = state.venue_policy().current();
    let health = state.stream_health().snapshot();
    let marks = state.marks().get_all_any();
    let entitlements = crate::data_plans::entitlements(pool).await.map_err(map_db_error)?;
    let markets = crate::derivative_markets::load(pool).await.map_err(map_db_error)?;

    // Venues with listings, and every derivatives market even before its
    // contracts load: that is when its missing contract source shows.
    let venues: BTreeSet<&str> = groups.iter().map(|g| g.venue.as_str()).chain(markets.iter().map(|m| m.venue.as_str())).collect();
    let rows = venues
        .into_iter()
        .map(|venue| {
            let groups: Vec<&Group> = groups.iter().filter(|g| g.venue == venue).collect();
            let held_here: Vec<&Listing> = held.iter().filter(|l| l.venue == venue).collect();
            let listed = venue_products(&policy, venue);
            let markets_here: Vec<&DerivativeMarket> = markets.iter().filter(|m| m.venue == venue).collect();
            let mut next_rank = 0;
            let products = listed
                .iter()
                .map(|(p, enabled, _)| {
                    let covers: i64 = groups
                        .iter()
                        .map(|g| {
                            let facts = ListingFacts {
                                symbol: None,
                                venue,
                                instrument_class: g.instrument_class.as_deref(),
                                asset_class: g.asset_class.as_deref(),
                                ibkr: true,
                            };
                            match (product_covers(p, &facts), p.code == IBKR_TWS) {
                                (false, _) => 0,
                                (true, true) => g.ibkr,
                                (true, false) => g.listings,
                            }
                        })
                        .sum();
                    let covered: Vec<&Listing> = held_here.iter().copied().filter(|l| product_covers(p, &l.facts())).collect();
                    let refusals: Vec<String> = covered.iter().filter_map(|l| refusal(p.code, l.id)).collect();
                    let stream = stream_of(&health, p.code);
                    let evidence = entitlements.get(&(p.code.to_string(), venue.to_string()));
                    let kind = displayed_kind(p.kind, evidence.map(|e| e.level));
                    let inputs = StatusInputs {
                        kind: Some(kind),
                        quotes: p.quotes,
                        public: is_public(p.code),
                        stream: stream.map(|s| (s.state, s.last_error.as_deref())),
                        held_covered: covered.len(),
                        refusals,
                        latest_delayed: latest_delayed(&marks, p.code, covered.iter().copied()),
                        entitlement: evidence.map(|e| (e.level, e.reason.clone())),
                    };
                    let (status, note) = status_of(&inputs, Some(p));
                    // A different market never prices the venue, whatever it lists.
                    // Display: by the kind shown (Alpaca with SIP is a relay).
                    let covers = if kind == ProductKind::DifferentMarket { 0 } else { covers.max(0) as u32 };
                    let note = covers_note(status, covers, note);
                    let rank = policy.rank(venue, p.code).map(|_| {
                        next_rank += 1;
                        next_rank
                    });
                    VenueProduct {
                        code: p.code.into(),
                        provider: p.provider.into(),
                        label: p.label.into(),
                        kind: kind.into(),
                        status,
                        covers,
                        rank,
                        enabled: *enabled,
                        available: p.quotes || p.closes,
                        plan: evidence.map(|e| plan_info(p.code, e)),
                        note,
                        contracts: listed_contracts(p, &markets_here, state.contract_sources().get(p.code).as_deref()),
                    }
                })
                .collect();
            let covering: Vec<&(Product, bool, bool)> = listed.iter().filter(|(p, _, _)| p.covers.venue(venue)).collect();
            VenueSources {
                venue: venue.to_string(),
                label: labels.get(venue).cloned().unwrap_or_else(|| venue.to_string()),
                listings: groups.iter().map(|g| g.listings).sum::<i64>().max(0) as u32,
                listings_held: groups.iter().map(|g| g.held).sum::<i64>().max(0) as u32,
                exclusive: !covering.is_empty() && covering.iter().all(|(p, _, _)| p.kind == ProductKind::OwnFeed),
                products,
                contract_markets: contract_markets(&markets_here),
            }
        })
        .collect();
    Ok(Json(rows))
}

// ---------------------------------------------------------------------------
// Saving
// ---------------------------------------------------------------------------

fn unprocessable(message: String) -> AdminError {
    AdminError::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// The rows to store for `venue`, `(product, enabled)` best first. `order`
/// must list every product covering the venue exactly once; `disabled` only
/// products of `order`.
pub(crate) fn validate(venue: &str, body: &SaveVenueSources) -> Result<Vec<(String, bool)>, AdminError> {
    let registry = products();
    let covering: Vec<&str> = registry.iter().filter(|p| p.covers.venue(venue)).map(|p| p.code).collect();
    if covering.is_empty() {
        return Err(AdminError::new(StatusCode::NOT_FOUND, format!("no data product covers venue {venue}")));
    }
    let mut seen = HashSet::new();
    for code in &body.order {
        if !registry.iter().any(|p| p.code == code) {
            return Err(unprocessable(format!("unknown product {code}")));
        }
        if !covering.contains(&code.as_str()) {
            return Err(unprocessable(format!("{code} does not cover venue {venue}")));
        }
        if !seen.insert(code.as_str()) {
            return Err(unprocessable(format!("{code} is listed twice")));
        }
    }
    if let Some(missing) = covering.iter().find(|c| !seen.contains(*c)) {
        return Err(unprocessable(format!("order must list every product covering {venue}; {missing} is missing")));
    }
    if let Some(stray) = body.disabled.iter().find(|c| !seen.contains(c.as_str())) {
        return Err(unprocessable(format!("{stray} is disabled but not in the order")));
    }
    Ok(body.order.iter().map(|c| (c.clone(), !body.disabled.contains(c))).collect())
}

/// Save a venue's product order and which products are disabled; the mark
/// router uses the new order at once.
#[utoipa::path(
    put, path = "/admin/venue-sources/{venue}", tag = "admin",
    params(("venue" = String, Path, description = "Venue code (instrument.venue)")),
    request_body = SaveVenueSources,
    responses(
        (status = 204, description = "Saved; the mark router reloaded"),
        (status = 404, description = "No data product covers the venue"),
        (status = 422, description = "The order is not every covering product once, or names a product that does not cover the venue"),
    ),
    security(("bearer_token" = []))
)]
pub async fn save_venue_sources(
    State(state): State<AppState>,
    Path(venue): Path<String>,
    Json(body): Json<SaveVenueSources>,
) -> Result<StatusCode, AdminError> {
    let rows = validate(&venue, &body)?;
    let pool = state.pool();
    let mut tx = pool.begin().await.map_err(map_db_error)?;
    // Saves of one venue run one after another; a concurrent one would hit the
    // (venue, product) key between our DELETE and INSERT. Last write wins.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('venue_source:' || $1))")
        .bind(&venue)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
    let before: Vec<(String, bool)> = sqlx::query_as("SELECT product, enabled FROM venue_source WHERE venue = $1 ORDER BY rank")
        .bind(&venue)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
    sqlx::query("DELETE FROM venue_source WHERE venue = $1").bind(&venue).execute(&mut *tx).await.map_err(map_db_error)?;
    for (rank, (product, enabled)) in rows.iter().enumerate() {
        sqlx::query("INSERT INTO venue_source (venue, product, rank, enabled) VALUES ($1, $2, $3, $4)")
            .bind(&venue)
            .bind(product)
            .bind(rank as i32)
            .bind(enabled)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
    }
    // Another order or enabled set: bar history fetched under the old one is
    // asked again, so a newly enabled product gets its turn.
    if before != rows {
        crate::bars::forget_coverage(&mut tx, &venue).await.map_err(map_db_error)?;
    }
    tx.commit().await.map_err(map_db_error)?;
    state.venue_policy().reload(pool).await.map_err(|e| {
        AdminError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("saved, but the mark router could not reload: {e}"))
    })?;
    tracing::info!(venue, order = ?rows, "venue sources saved");
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Check an instrument
// ---------------------------------------------------------------------------

/// One product of the listing's venue, as the check weighs it.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub code: String,
    pub label: String,
    /// Has a row in the venue's policy.
    pub in_policy: bool,
    pub enabled: bool,
    pub different_market: bool,
    pub covers_listing: bool,
    /// Why it cannot cover the listing, when it does not.
    pub not_covered: String,
    pub status: SourceStatus,
    pub note: Option<String>,
}

/// Walk the venue's products in order: the first usable one wins, the other
/// usable ones are backups, every other product is skipped with why.
pub(crate) fn explain(candidates: &[Candidate]) -> (Option<CheckedProduct>, Vec<CheckedProduct>, Vec<SkippedProduct>) {
    let mut usable = Vec::new();
    let mut skipped = Vec::new();
    for c in candidates {
        let reason = if c.different_market {
            Some("prices a different market".to_string())
        } else if !c.in_policy {
            Some("not in the venue's order yet".to_string())
        } else if !c.enabled {
            Some("disabled for this venue".to_string())
        } else if !c.covers_listing {
            Some(c.not_covered.clone())
        } else if !c.status.usable() {
            Some(match &c.note {
                Some(n) => format!("{}: {n}", c.status.text()),
                None => c.status.text().to_string(),
            })
        } else {
            None
        };
        match reason {
            Some(reason) => skipped.push(SkippedProduct { code: c.code.clone(), label: c.label.clone(), reason }),
            None => usable.push(CheckedProduct { code: c.code.clone(), label: c.label.clone(), status: c.status }),
        }
    }
    let mut usable = usable.into_iter();
    let winner = usable.next();
    (winner, usable.collect(), skipped)
}

/// Explain which product prices a listing, which would take over, and why
/// every other product of its venue is skipped.
#[utoipa::path(
    get, path = "/admin/venue-sources/check", tag = "admin",
    params(CheckQuery),
    responses(
        (status = 200, description = "OK", body = SourceCheck),
        (status = 404, description = "No active or held listing with that symbol"),
        (status = 409, description = "The symbol trades on several venues; pass venue"),
    ),
    security(("bearer_token" = []))
)]
pub async fn check_instrument(
    State(state): State<AppState>,
    Query(q): Query<CheckQuery>,
) -> Result<Json<SourceCheck>, AdminError> {
    let pool = state.pool();
    let symbol = q.symbol.trim();
    let venue = q.venue.as_deref().map(str::trim).filter(|v| !v.is_empty());
    let found: Vec<Listing> = sqlx::query_as(&format!(
        "{LISTINGS} SELECT * FROM listing WHERE symbol = $1 AND ($2::text IS NULL OR venue = $2) ORDER BY held DESC, id DESC"
    ))
    .bind(symbol)
    .bind(venue)
    .fetch_all(pool)
    .await
    .map_err(map_db_error)?;
    let Some(listing) = found.first().cloned() else {
        return Err(AdminError::new(StatusCode::NOT_FOUND, format!("no active or held listing {symbol}")));
    };
    let mut venues: Vec<&str> = found.iter().map(|l| l.venue.as_str()).collect();
    venues.sort_unstable();
    venues.dedup();
    if venues.len() > 1 {
        return Err(AdminError::new(
            StatusCode::CONFLICT,
            format!("{symbol} trades on several venues: {}; pass venue", venues.join(", ")),
        ));
    }

    let policy = state.venue_policy().current();
    let health = state.stream_health().snapshot();
    let mark = state.marks().get_any(listing.id);
    let entitlements = crate::data_plans::entitlements(pool).await.map_err(map_db_error)?;
    let facts = listing.facts();
    let candidates: Vec<Candidate> = venue_products(&policy, &listing.venue)
        .into_iter()
        .map(|(p, enabled, in_policy)| {
            let covers_listing = product_covers(&p, &facts);
            let refusals: Vec<String> = refusal(p.code, listing.id).into_iter().collect();
            let stream = stream_of(&health, p.code);
            // Status as the board shows it; `different_market` (ranking) stays static.
            let evidence = entitlements.get(&(p.code.to_string(), listing.venue.clone()));
            let inputs = StatusInputs {
                kind: Some(displayed_kind(p.kind, evidence.map(|e| e.level))),
                quotes: p.quotes,
                public: is_public(p.code),
                stream: stream.map(|s| (s.state, s.last_error.as_deref())),
                held_covered: usize::from(covers_listing),
                refusals,
                latest_delayed: mark.as_ref().is_some_and(|m| m.source == p.code && m.delayed),
                entitlement: evidence.map(|e| (e.level, e.reason.clone())),
            };
            let (status, note) = status_of(&inputs, Some(&p));
            let not_covered = if p.code == IBKR_TWS {
                "no IBKR contract (conId) for this listing".to_string()
            } else {
                "does not cover this listing".to_string()
            };
            Candidate {
                code: p.code.into(),
                label: p.label.into(),
                in_policy,
                enabled,
                different_market: p.kind == ProductKind::DifferentMarket,
                covers_listing,
                not_covered,
                status,
                note,
            }
        })
        .collect();
    let (winner, backups, skipped) = explain(&candidates);

    let pricing = crate::pricing::price_all(&state, &[(listing.id, Some(listing.venue.clone()))], chrono::Utc::now())
        .await
        .ok()
        .and_then(|mut m| m.remove(&listing.id))
        .map(|priced| match priced.valuation {
            Valuation::Priced { price, step, source, delayed, at_close, .. } => CheckPricing {
                price: Some(price),
                step: Some(crate::pricing::step_str(step).to_string()),
                at_close,
                source: Some(source),
                delayed,
                no_price_reason: None,
            },
            Valuation::NoPrice { reason } => {
                CheckPricing { price: None, step: None, at_close: false, source: None, delayed: false, no_price_reason: Some(reason) }
            }
        });

    Ok(Json(SourceCheck {
        listing: CheckedListing {
            instrument_id: listing.id,
            symbol: listing.symbol,
            name: listing.name,
            venue: listing.venue,
            instrument_class: listing.instrument_class,
            held: listing.held,
        },
        winner,
        backups,
        skipped,
        pricing,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz_schema_tests::migrated_db;
    use crate::groups_api::tests::{person, portfolio, state};

    fn live() -> Option<(StreamState, Option<&'static str>)> {
        Some((StreamState::Live, None))
    }

    fn inputs() -> StatusInputs<'static> {
        StatusInputs { kind: Some(ProductKind::BrokerRelay), quotes: true, public: false, stream: live(), ..Default::default() }
    }

    fn status(i: &StatusInputs) -> SourceStatus {
        status_of(i, None).0
    }

    // ── status: one test per status, plus precedence ──────────────────────

    #[test]
    fn status_live() {
        assert_eq!(status_of(&inputs(), None), (SourceStatus::Live, None));
    }

    #[test]
    fn status_delayed() {
        let i = StatusInputs { latest_delayed: true, ..inputs() };
        assert_eq!(status(&i), SourceStatus::Delayed);
    }

    #[test]
    fn status_down() {
        for state in [StreamState::Down, StreamState::Connecting] {
            let i = StatusInputs { stream: Some((state, Some("IB Gateway lost its connection to IBKR"))), latest_delayed: true, ..inputs() };
            let (s, note) = status_of(&i, None);
            assert_eq!(s, SourceStatus::Down, "{state:?}");
            assert_eq!(note.as_deref(), Some("IB Gateway lost its connection to IBKR"));
        }
    }

    #[test]
    fn status_stopped() {
        let reason = "no IB Gateway address set";
        let i = StatusInputs { stream: Some((StreamState::Stopped, Some(reason))), latest_delayed: true, ..inputs() };
        assert_eq!(status_of(&i, None), (SourceStatus::Stopped, Some(reason.to_string())));
    }

    #[test]
    fn a_product_covering_nothing_says_so() {
        assert_eq!(covers_note(SourceStatus::Live, 0, None).as_deref(), Some("no listings it can price"));
        assert_eq!(
            covers_note(SourceStatus::NotSetUp, 0, Some("Add a Databento API key to use it.".into())).as_deref(),
            Some("no listings it can price; Add a Databento API key to use it.")
        );
        assert_eq!(covers_note(SourceStatus::Live, 3, None), None);
        let dm = Some("Prices a different market".to_string());
        assert_eq!(covers_note(SourceStatus::DifferentMarket, 0, dm.clone()), dm);
    }

    #[test]
    fn status_off() {
        let i = StatusInputs { kind: Some(ProductKind::OwnFeed), public: true, stream: None, ..inputs() };
        assert_eq!(status(&i), SourceStatus::Off);
    }

    #[test]
    fn status_not_set_up() {
        let ibkr = products().into_iter().find(|p| p.code == IBKR_TWS).unwrap();
        let (s, note) = status_of(&StatusInputs { stream: None, ..inputs() }, Some(&ibkr));
        assert_eq!(s, SourceStatus::NotSetUp);
        assert!(note.unwrap().contains("IBKR"));
        // A product the build has no quote feed for, whatever its stream.
        assert_eq!(status(&StatusInputs { quotes: false, ..inputs() }), SourceStatus::NotSetUp);
    }

    #[test]
    fn status_not_subscribed() {
        let refused = "IBKR: no market data subscription".to_string();
        let i = StatusInputs { held_covered: 2, refusals: vec![refused.clone(), refused.clone()], latest_delayed: true, ..inputs() };
        assert_eq!(status_of(&i, None), (SourceStatus::NotSubscribed, Some(refused.clone())));
        // Only some refused: still live, with a note.
        let some = StatusInputs { held_covered: 3, refusals: vec![refused.clone()], ..inputs() };
        let (s, note) = status_of(&some, None);
        assert_eq!(s, SourceStatus::Live);
        assert_eq!(note.unwrap(), format!("1 of 3 held listings have no line: {refused}"));
        // The line limit is not a missing subscription.
        let capped = StatusInputs { held_covered: 1, refusals: vec![LINE_LIMIT_REASON.into()], ..inputs() };
        assert_eq!(status(&capped), SourceStatus::Live);
    }

    #[test]
    fn entitlement_none_is_not_subscribed() {
        let i = StatusInputs { entitlement: Some((Level::None, "no plan".into())), ..inputs() };
        assert_eq!(status_of(&i, None), (SourceStatus::NotSubscribed, Some("no plan".into())));
        let silent = StatusInputs { entitlement: Some((Level::None, String::new())), ..inputs() };
        assert_eq!(status_of(&silent, None), (SourceStatus::NotSubscribed, None), "an empty reason is no note");
        let silent = StatusInputs { entitlement: Some((Level::OtherMarket, String::new())), ..inputs() };
        assert_eq!(status_of(&silent, None), (SourceStatus::DifferentMarket, None));
    }

    #[test]
    fn other_market_entitlement_is_different_market() {
        let i = StatusInputs { entitlement: Some((Level::OtherMarket, "IEX only".into())), ..inputs() };
        assert_eq!(status(&i), SourceStatus::DifferentMarket);
    }

    #[test]
    fn delayed_entitlement_is_delayed_before_any_quote() {
        let i = StatusInputs { entitlement: Some((Level::Delayed, "delayed".into())), ..inputs() };
        assert_eq!(status(&i), SourceStatus::Delayed);
        let down = StatusInputs { stream: Some((StreamState::Down, Some("x"))), ..i };
        assert_eq!(status(&down), SourceStatus::Down, "a down stream still shows down");
    }

    #[test]
    fn no_entitlement_is_todays_status() {
        assert_eq!(status_of(&StatusInputs { entitlement: None, ..inputs() }, None), (SourceStatus::Live, None));
        let i = StatusInputs { entitlement: Some((Level::Realtime, "ok".into())), ..inputs() };
        assert_eq!(status_of(&i, None), (SourceStatus::Live, None));
    }

    #[test]
    fn displayed_kind_follows_the_entitlement() {
        use ProductKind::*;
        assert_eq!(displayed_kind(DifferentMarket, Some(Level::Realtime)), BrokerRelay);
        assert_eq!(displayed_kind(DifferentMarket, Some(Level::Delayed)), BrokerRelay);
        assert_eq!(displayed_kind(DifferentMarket, Some(Level::None)), DifferentMarket);
        assert_eq!(displayed_kind(DifferentMarket, None), DifferentMarket);
        assert_eq!(displayed_kind(BrokerRelay, Some(Level::OtherMarket)), DifferentMarket);
        assert_eq!(displayed_kind(BrokerRelay, Some(Level::Realtime)), BrokerRelay);
        assert_eq!(displayed_kind(OwnFeed, Some(Level::Delayed)), OwnFeed);
    }

    fn evidence(level: Level, plan: Option<&str>) -> crate::data_plans::Evidence {
        crate::data_plans::Evidence {
            level,
            source: crate::data_plans::Source::Manual,
            plan: plan.map(String::from),
            reason: String::new(),
            at: chrono::Utc::now(),
        }
    }

    #[test]
    fn plan_label_is_the_connector_plan_else_level_words() {
        assert_eq!(plan_info("ALPACA", &evidence(Level::Realtime, Some("algo_trader_plus"))).label, "Algo Trader Plus (SIP)");
        assert_eq!(plan_info("ALPACA", &evidence(Level::Realtime, Some("nope"))).label, "real-time");
        assert_eq!(plan_info("IBKR_TWS", &evidence(Level::Delayed, Some("algo_trader_plus"))).label, "delayed");
        assert_eq!(plan_info("IBKR_TWS", &evidence(Level::OtherMarket, None)).label, "other market");
        let none = plan_info("IBKR_TWS", &evidence(Level::None, None));
        assert_eq!((none.label.as_str(), none.source.as_str()), ("not subscribed", "manual"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn alpaca_with_sip_shows_as_relay() {
        let pool = migrated_db().await;
        fixture(&pool).await;
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ('ALPACA-T', 'ALPACA', 'PAPER', 'ACTIVE')")
            .execute(&pool).await.unwrap();
        let st = state(pool.clone());
        st.venue_policy().reload(&pool).await.unwrap();
        let Json(before) = list_venue_sources(State(st.clone())).await.unwrap();
        let b = product(row(&before, "XNAS"), "ALPACA");
        assert!(b.plan.is_none());

        let d = gateway::md::plans::Detected {
            plan: Some("algo_trader_plus"),
            grants: vec![("XNAS".into(), Level::Realtime)],
            reason: "SIP".into(),
        };
        crate::data_plans::record_detected(&pool, "ALPACA-T", "ALPACA", &d).await.unwrap();
        let Json(rows) = list_venue_sources(State(st.clone())).await.unwrap();
        let a = product(row(&rows, "XNAS"), "ALPACA");
        assert_eq!(a.kind, SourceKind::BrokerRelay);
        assert_eq!(a.covers, 3, "as a relay it covers the venue's listings");
        assert_eq!(a.status, SourceStatus::NotSetUp);
        assert!(a.note.as_deref().unwrap().contains("Alpaca"), "the feed is not running in this test: {:?}", a.note);
        assert_eq!((a.rank, a.enabled), (b.rank, b.enabled), "ranking is unchanged");
        let plan = a.plan.as_ref().unwrap();
        assert_eq!((plan.label.as_str(), plan.source.as_str()), ("Algo Trader Plus (SIP)", "detected"));
        assert!(product(row(&rows, "XNYS"), "ALPACA").plan.is_none(), "no evidence for XNYS");
    }

    fn market(venue: &str, kind: MarketKind, label: &str) -> DerivativeMarket {
        DerivativeMarket {
            venue: venue.into(),
            kind,
            label: label.into(),
            underlying_asset_classes: vec![],
            underlying_venues: None,
            own_roots: false,
            identity_scheme: crate::derivative_markets::IdentityScheme::Exchange,
        }
    }

    /// A product's Contracts badge names only the kinds the venue's own
    /// derivatives markets list: IBKR lists options and futures, but on an
    /// options-only market it is an options source, and on a plain venue none.
    #[test]
    fn a_product_lists_contracts_only_for_the_venues_markets() {
        let registry = products();
        let ibkr = registry.iter().find(|p| p.code == IBKR_TWS).unwrap();
        let opra = market("OPRA", MarketKind::Options, "US listed options");
        let cme = market("XCME", MarketKind::Futures, "CME futures");
        assert_eq!(listed_contracts(ibkr, &[&opra], None), ["options"]);
        assert_eq!(listed_contracts(ibkr, &[&cme, &opra], None), ["futures", "options"]);
        assert!(listed_contracts(ibkr, &[], None).is_empty());
        let binance = registry.iter().find(|p| p.code == "BINANCE").unwrap();
        assert!(listed_contracts(binance, &[&opra], None).is_empty(), "declares no contracts");
        // A registered source answers per market: IBKR lists CME futures but
        // not options on them.
        let source = gateway::connectors::ibkr_tws::contracts::IbkrContracts::new(std::sync::Arc::new(|| None));
        let cme_options = market("XCME", MarketKind::Options, "CME options");
        assert_eq!(listed_contracts(ibkr, &[&cme, &cme_options], Some(&source)), ["futures"]);
        assert_eq!(listed_contracts(ibkr, &[&opra], Some(&source)), ["options"]);
        let shown = contract_markets(&[&cme]);
        assert_eq!((shown[0].kind.as_str(), shown[0].label.as_str()), ("futures", "CME futures"));
    }

    /// A derivatives market is on the board before any of its contracts are
    /// loaded (that is when its contract source matters most), with its
    /// markets and the products that list contracts for it.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_derivatives_market_without_listings_is_on_the_board() {
        let pool = migrated_db().await;
        fixture(&pool).await;
        let st = state(pool.clone());
        st.venue_policy().reload(&pool).await.unwrap();
        let Json(rows) = list_venue_sources(State(st.clone())).await.unwrap();
        let opra = row(&rows, "OPRA");
        assert_eq!(opra.listings, 0);
        let markets: Vec<(&str, &str)> = opra.contract_markets.iter().map(|m| (m.kind.as_str(), m.label.as_str())).collect();
        assert_eq!(markets, [("options", "US listed options")]);
        assert_eq!(product(opra, IBKR_TWS).contracts, ["options"]);
        assert!(row(&rows, "XNAS").contract_markets.is_empty());
        assert!(product(row(&rows, "XNAS"), IBKR_TWS).contracts.is_empty(), "XNAS lists no contracts");
    }

    #[test]
    fn status_different_market() {
        // Beats everything, even a live stream.
        let i = StatusInputs { kind: Some(ProductKind::DifferentMarket), quotes: false, stream: None, ..inputs() };
        assert_eq!(status(&i), SourceStatus::DifferentMarket);
        let i = StatusInputs { kind: Some(ProductKind::DifferentMarket), ..inputs() };
        assert_eq!(status(&i), SourceStatus::DifferentMarket);
    }

    #[test]
    fn status_serialises_as_the_board_reads_it() {
        let all = [
            (SourceStatus::Live, "live"),
            (SourceStatus::Delayed, "delayed"),
            (SourceStatus::Down, "down"),
            (SourceStatus::Off, "off"),
            (SourceStatus::NotSetUp, "not_set_up"),
            (SourceStatus::NotSubscribed, "not_subscribed"),
            (SourceStatus::Stopped, "stopped"),
            (SourceStatus::DifferentMarket, "different_market"),
        ];
        for (s, text) in all {
            assert_eq!(serde_json::to_value(s).unwrap(), serde_json::json!(text));
        }
    }

    // ── check ─────────────────────────────────────────────────────────────

    fn candidate(code: &str, status: SourceStatus) -> Candidate {
        Candidate {
            code: code.into(),
            label: code.into(),
            in_policy: true,
            enabled: true,
            different_market: false,
            covers_listing: true,
            not_covered: "does not cover this listing".into(),
            status,
            note: None,
        }
    }

    #[test]
    fn check_explains_winner_backups_and_skips() {
        let cands = vec![
            Candidate { enabled: false, ..candidate("OFF_BY_USER", SourceStatus::Live) },
            Candidate { note: Some("Add a Databento API key to use it.".into()), ..candidate("UNSET", SourceStatus::NotSetUp) },
            candidate("FIRST", SourceStatus::Delayed),
            Candidate { covers_listing: false, ..candidate("ELSEWHERE", SourceStatus::Live) },
            candidate("SECOND", SourceStatus::Live),
            Candidate { different_market: true, ..candidate("IEX", SourceStatus::DifferentMarket) },
            Candidate { in_policy: false, enabled: false, ..candidate("NEW", SourceStatus::Live) },
        ];
        let (winner, backups, skipped) = explain(&cands);
        assert_eq!(winner.unwrap(), CheckedProduct { code: "FIRST".into(), label: "FIRST".into(), status: SourceStatus::Delayed });
        assert_eq!(backups.iter().map(|b| b.code.as_str()).collect::<Vec<_>>(), ["SECOND"]);
        let reasons: Vec<(&str, &str)> = skipped.iter().map(|s| (s.code.as_str(), s.reason.as_str())).collect();
        assert_eq!(
            reasons,
            [
                ("OFF_BY_USER", "disabled for this venue"),
                ("UNSET", "not set up: Add a Databento API key to use it."),
                ("ELSEWHERE", "does not cover this listing"),
                ("IEX", "prices a different market"),
                ("NEW", "not in the venue's order yet"),
            ]
        );
        let (none, no_backups, _) = explain(&[candidate("DOWN", SourceStatus::Down)]);
        assert!(none.is_none() && no_backups.is_empty());
    }

    // ── saving ────────────────────────────────────────────────────────────

    /// The Databento datasets on the XNAS row (listed only), in registry order.
    const XNAS_DATABENTO: [&str; 4] = ["DATABENTO_EQUS_MINI", "DATABENTO_EQUS_SUMMARY", "DATABENTO_XNAS_ITCH", "DATABENTO_XNAS_BASIC"];

    /// A full XNAS order: `first`, then the Databento datasets.
    fn xnas(first: &[&'static str]) -> Vec<&'static str> {
        first.iter().copied().chain(XNAS_DATABENTO).collect()
    }

    fn body(order: &[&str], disabled: &[&str]) -> SaveVenueSources {
        SaveVenueSources { order: order.iter().map(|s| s.to_string()).collect(), disabled: disabled.iter().map(|s| s.to_string()).collect() }
    }

    fn refused(venue: &str, b: SaveVenueSources) -> (StatusCode, String) {
        let e = validate(venue, &b).unwrap_err();
        (e.status(), e.message().to_string())
    }

    #[tokio::test]
    async fn a_product_not_covering_the_venue_is_refused() {
        let (s, m) = refused("XNAS", body(&["IBKR_TWS", "ALPACA", "BINANCE"], &[]));
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(m.contains("BINANCE"), "{m}");
        let (s, m) = refused("XNAS", body(&["IBKR_TWS", "NOPE"], &[]));
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(m.contains("NOPE"), "{m}");
        let (_, m) = refused("XNAS", body(&["IBKR_TWS"], &[]));
        assert!(m.contains("ALPACA") && m.contains("missing"), "{m}");
        let (_, m) = refused("XNAS", body(&["IBKR_TWS", "ALPACA", "IBKR_TWS"], &[]));
        assert!(m.contains("twice"), "{m}");
        let (_, m) = refused("XNAS", body(&xnas(&["IBKR_TWS", "ALPACA"]), &["OKX"]));
        assert!(m.contains("OKX"), "{m}");
        assert_eq!(refused("NOWHERE", body(&[], &[])).0, StatusCode::NOT_FOUND);
        assert_eq!(
            validate("XNAS", &body(&xnas(&["ALPACA", "IBKR_TWS"]), &["ALPACA"])).unwrap()[..2],
            [("ALPACA".to_string(), false), ("IBKR_TWS".to_string(), true)]
        );

        // The handler refuses before it touches the store.
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/never_connect").unwrap();
        pool.close().await;
        let st = state(pool);
        let err = save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&["BINANCE"], &[]))).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // ── against Postgres ──────────────────────────────────────────────────

    struct Fixture {
        aapl: i64,
    }

    async fn instrument(pool: &sqlx::PgPool, symbol: &str, venue: &str, asset: &str, class: &str, ccy: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, $2, $1, $3, $4, $5, 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(symbol).bind(venue).bind(asset).bind(class).bind(ccy)
        .fetch_one(pool).await.unwrap()
    }

    /// XNAS: AAPL (IBKR conId, held), MSFT, DUP; XNYS: DUP; BINANCE: BTCUSDT.
    /// Policy rows: XNAS ALPACA (off) then IBKR_TWS; BINANCE BINANCE; XNYS none.
    async fn fixture(pool: &sqlx::PgPool) -> Fixture {
        for (code, name) in [("XNAS", "Nasdaq"), ("XNYS", "NYSE"), ("BINANCE", "Binance")] {
            sqlx::query("INSERT INTO venue (code, name, status) VALUES ($1, $2, 'ACTIVE') ON CONFLICT (code) DO UPDATE SET name = $2")
                .bind(code).bind(name).execute(pool).await.unwrap();
        }
        for code in ["USD", "USDT"] {
            sqlx::query("INSERT INTO currency (code, name) VALUES ($1, $1) ON CONFLICT (code) DO NOTHING").bind(code).execute(pool).await.unwrap();
        }
        let aapl = instrument(pool, "AAPL", "XNAS", "EQUITY", "SPOT", "USD").await;
        instrument(pool, "MSFT", "XNAS", "EQUITY", "SPOT", "USD").await;
        instrument(pool, "DUP", "XNAS", "EQUITY", "SPOT", "USD").await;
        instrument(pool, "DUP", "XNYS", "EQUITY", "SPOT", "USD").await;
        instrument(pool, "BTCUSDT", "BINANCE", "CRYPTO", "SPOT", "USDT").await;
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, native_id, is_tradeable) VALUES ($1, 'IBKR_TWS', 'AAPL', '265598', true)")
            .bind(aapl).execute(pool).await.unwrap();
        let pf = portfolio(pool).await;
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 10, 190, 0)")
            .bind(pf).bind(aapl.to_string()).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM venue_source").execute(pool).await.unwrap();
        sqlx::query("INSERT INTO venue_source (venue, product, rank, enabled) VALUES ('XNAS','ALPACA',0,false),('XNAS','IBKR_TWS',1,true),('BINANCE','BINANCE',0,true)")
            .execute(pool).await.unwrap();
        Fixture { aapl }
    }

    fn row<'a>(rows: &'a [VenueSources], venue: &str) -> &'a VenueSources {
        rows.iter().find(|r| r.venue == venue).unwrap_or_else(|| panic!("no row {venue}"))
    }

    fn product<'a>(r: &'a VenueSources, code: &str) -> &'a VenueProduct {
        r.products.iter().find(|p| p.code == code).unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn venues_list_products_in_policy_order() {
        let pool = migrated_db().await;
        let f = fixture(&pool).await;
        let st = state(pool.clone());
        st.venue_policy().reload(&pool).await.unwrap();

        let Json(rows) = list_venue_sources(State(st.clone())).await.unwrap();
        let venues: Vec<&str> = rows.iter().map(|r| r.venue.as_str()).collect();
        assert_eq!(venues, ["BINANCE", "OPRA", "XCME", "XNAS", "XNYS"], "OPRA, XCME: derivatives markets, listed before any contracts load");

        let xnas = row(&rows, "XNAS");
        assert_eq!((xnas.label.as_str(), xnas.listings, xnas.listings_held, xnas.exclusive), ("Nasdaq", 3, 1, false));
        let codes: Vec<&str> = xnas.products.iter().map(|p| p.code.as_str()).collect();
        assert_eq!(codes[..2], ["ALPACA", "IBKR_TWS"], "policy order, not registry order");
        assert_eq!(codes[2..], XNAS_DATABENTO, "products without a row follow, listed only");
        let equs = product(xnas, "DATABENTO_EQUS_MINI");
        assert_eq!((equs.status, equs.label.as_str()), (SourceStatus::NotSetUp, "Databento EQUS.MINI"));
        let alpaca = product(xnas, "ALPACA");
        assert_eq!((alpaca.status, alpaca.rank, alpaca.enabled, alpaca.covers), (SourceStatus::NotSetUp, None, false, 3), "the fixture's row is off");
        assert_eq!(alpaca.kind, SourceKind::BrokerRelay);
        let ibkr = product(xnas, IBKR_TWS);
        assert_eq!((ibkr.status, ibkr.rank, ibkr.enabled, ibkr.covers), (SourceStatus::NotSetUp, Some(1), true, 1), "only AAPL has a conId");
        assert_eq!(ibkr.kind, SourceKind::BrokerRelay);

        // No rows yet: covering products in registry order, not ranking.
        let xnys = row(&rows, "XNYS");
        let codes: Vec<(&str, Option<u32>, bool)> = xnys.products.iter().map(|p| (p.code.as_str(), p.rank, p.enabled)).collect();
        assert_eq!(codes[..2], [("IBKR_TWS", None, false), ("ALPACA", None, false)]);
        let ibkr_xnys = product(xnys, IBKR_TWS);
        assert_eq!(ibkr_xnys.covers, 0, "DUP on XNYS has no conId");
        assert!(ibkr_xnys.note.as_deref().unwrap().starts_with("no listings it can price"), "{:?}", ibkr_xnys.note);

        let binance = row(&rows, "BINANCE");
        assert!(binance.exclusive);
        let feed = product(binance, "BINANCE");
        assert_eq!((feed.status, feed.covers, feed.rank), (SourceStatus::Off, 1, Some(1)));

        // Streams up, and IBKR's AAPL quote is delayed data.
        st.stream_health().handle("BINANCE", "SPOT", StreamKind::Feed).set_live();
        st.stream_health().handle("IBKR_TWS", "QUOTES", StreamKind::Feed).set_live();
        st.marks().set(f.aapl, 190.0, 190.1, None, IBKR_TWS, true);
        let Json(rows) = list_venue_sources(State(st.clone())).await.unwrap();
        assert_eq!(product(row(&rows, "BINANCE"), "BINANCE").status, SourceStatus::Live);
        assert_eq!(product(row(&rows, "XNAS"), IBKR_TWS).status, SourceStatus::Delayed);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn saving_an_order_reloads_the_router() {
        let pool = migrated_db().await;
        fixture(&pool).await;
        let st = state(pool.clone());
        st.venue_policy().reload(&pool).await.unwrap();
        let changes = st.venue_policy().subscribe();

        let saved = save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&xnas(&["IBKR_TWS", "ALPACA"]), &["ALPACA"])))
            .await
            .unwrap();
        assert_eq!(saved, StatusCode::NO_CONTENT);
        assert!(changes.has_changed().unwrap(), "the router is signalled");
        let policy = st.venue_policy().current();
        assert_eq!(policy.order("XNAS")[..2], [("IBKR_TWS".to_string(), true), ("ALPACA".to_string(), false)]);
        assert_eq!(policy.rank("XNAS", IBKR_TWS), Some(0));
        assert_eq!(policy.order("BINANCE"), vec![("BINANCE".to_string(), true)], "other venues untouched");

        // Disabling the only XNAS source leaves it unranked.
        save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&xnas(&["IBKR_TWS", "ALPACA"]), &xnas(&["IBKR_TWS", "ALPACA"]))))
            .await
            .unwrap();
        assert_eq!(st.venue_policy().current().rank("XNAS", IBKR_TWS), None);
        let Json(rows) = list_venue_sources(State(st.clone())).await.unwrap();
        assert!(row(&rows, "XNAS").products.iter().all(|p| p.rank.is_none() && !p.enabled));
    }

    /// A changed order or enabled set forgets the venue's bar fetch coverage
    /// (a newly enabled product gets asked); saving the same again does not,
    /// and other venues keep theirs.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn changing_a_venues_sources_forgets_its_bar_coverage() {
        let pool = migrated_db().await;
        let f = fixture(&pool).await;
        let st = state(pool.clone());
        st.venue_policy().reload(&pool).await.unwrap();
        let btc: i64 = sqlx::query_scalar("SELECT id FROM instrument WHERE symbol = 'BTCUSDT'").fetch_one(&pool).await.unwrap();
        let cover = |id: i64| {
            sqlx::query("INSERT INTO market_bar_fetch (instrument_id, tier, range_from, range_to, product) VALUES ($1, '1m', now() - interval '2 hours', now() - interval '1 hour', 'X')")
                .bind(id)
                .execute(&pool)
        };
        let count = |id: i64| sqlx::query_scalar::<_, i64>("SELECT count(*) FROM market_bar_fetch WHERE instrument_id = $1").bind(id).fetch_one(&pool);
        let same = xnas(&["ALPACA", "IBKR_TWS"]);
        save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&same, &["ALPACA"]))).await.unwrap();
        cover(f.aapl).await.unwrap();
        cover(btc).await.unwrap();
        // The same order and enabled set as stored: nothing forgotten.
        save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&same, &["ALPACA"]))).await.unwrap();
        assert_eq!(count(f.aapl).await.unwrap(), 1);
        // ALPACA enabled: XNAS coverage goes, BINANCE's stays.
        save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&same, &[]))).await.unwrap();
        assert_eq!((count(f.aapl).await.unwrap(), count(btc).await.unwrap()), (0, 1));
        // A new order alone also counts.
        cover(f.aapl).await.unwrap();
        save_venue_sources(State(st.clone()), Path("XNAS".into()), Json(body(&xnas(&["IBKR_TWS", "ALPACA"]), &[]))).await.unwrap();
        assert_eq!(count(f.aapl).await.unwrap(), 0);
    }

    /// Two saves of one venue at once: both succeed, one after the other, and
    /// the table holds exactly one of them.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn concurrent_saves_of_one_venue_both_succeed() {
        let pool = migrated_db().await;
        fixture(&pool).await;
        let st = state(pool.clone());
        let save = |order: &'static [&'static str]| {
            let st = st.clone();
            tokio::spawn(async move { save_venue_sources(State(st), Path("XNAS".into()), Json(body(&xnas(order), &[]))).await })
        };
        for _ in 0..10 {
            let (a, b) = (save(&["IBKR_TWS", "ALPACA"]), save(&["ALPACA", "IBKR_TWS"]));
            assert_eq!(a.await.unwrap().unwrap(), StatusCode::NO_CONTENT);
            assert_eq!(b.await.unwrap().unwrap(), StatusCode::NO_CONTENT);
            let rows: Vec<(String, i32)> = sqlx::query_as("SELECT product, rank FROM venue_source WHERE venue = 'XNAS' ORDER BY rank")
                .fetch_all(&pool).await.unwrap();
            let order: Vec<&str> = rows.iter().map(|(p, _)| p.as_str()).collect();
            assert!(order == xnas(&["IBKR_TWS", "ALPACA"]) || order == xnas(&["ALPACA", "IBKR_TWS"]), "{rows:?}");
            let policy = st.venue_policy().current();
            let loaded: Vec<String> = policy.order("XNAS").into_iter().map(|(p, _)| p).collect();
            assert_eq!(loaded, order, "the router holds the last write");
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn check_names_the_listing_and_refuses_ambiguous_or_unknown_symbols() {
        let pool = migrated_db().await;
        let f = fixture(&pool).await;
        let st = state(pool.clone());
        st.venue_policy().reload(&pool).await.unwrap();
        st.stream_health().handle("IBKR_TWS", "QUOTES", StreamKind::Feed).set_live();
        let check = |symbol: &str, venue: Option<&str>| {
            let q = CheckQuery { symbol: symbol.into(), venue: venue.map(str::to_string) };
            check_instrument(State(st.clone()), Query(q))
        };

        let Json(aapl) = check("AAPL", None).await.unwrap();
        assert_eq!((aapl.listing.instrument_id, aapl.listing.venue.as_str(), aapl.listing.held), (f.aapl, "XNAS", true));
        assert_eq!(aapl.winner.unwrap().code, IBKR_TWS);
        assert!(aapl.backups.is_empty());
        assert_eq!(aapl.skipped[0], SkippedProduct { code: "ALPACA".into(), label: "Alpaca (SIP)".into(), reason: "disabled for this venue".into() });
        assert!(aapl.skipped[1..].iter().all(|s| s.code.starts_with("DATABENTO_")), "{:?}", aapl.skipped);

        let Json(msft) = check("MSFT", Some("XNAS")).await.unwrap();
        assert!(msft.winner.is_none());
        assert!(msft.skipped.iter().any(|s| s.code == IBKR_TWS && s.reason.contains("conId")));

        let dup = check("DUP", None).await.unwrap_err();
        assert_eq!(dup.status(), StatusCode::CONFLICT);
        assert!(dup.message().contains("XNAS") && dup.message().contains("XNYS"), "{}", dup.message());
        let Json(dup) = check("DUP", Some("XNYS")).await.unwrap();
        assert_eq!(dup.listing.venue, "XNYS");

        assert_eq!(check("NOPE", None).await.unwrap_err().status(), StatusCode::NOT_FOUND);

        // Entitlements count, as on the board: IBKR seen not subscribed on XNAS.
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ('IBKR_TWS-PAPER', 'IBKR_TWS', 'PAPER', 'ACTIVE')")
            .execute(&pool).await.unwrap();
        let o = gateway::md::plans::Observation {
            connection: "IBKR_TWS-PAPER".into(),
            product: IBKR_TWS,
            venue: "XNAS".into(),
            level: Level::None,
            reason: "no market data subscription".into(),
            at: chrono::Utc::now(),
        };
        crate::data_plans::record_observed(&pool, &o).await.unwrap();
        let Json(aapl) = check("AAPL", None).await.unwrap();
        assert!(aapl.winner.is_none(), "{:?}", aapl.winner);
        let ibkr = aapl.skipped.iter().find(|s| s.code == IBKR_TWS).unwrap();
        assert_eq!(ibkr.reason, "not subscribed: no market data subscription");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn non_admin_is_forbidden() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let pool = migrated_db().await;
        let st = state(pool.clone());
        let app = routes()
            .layer(axum::middleware::from_fn_with_state(st.clone(), crate::auth::admin_middleware))
            .with_state(st.clone());
        let cookie = crate::sessions::cookie_name(&st.session_config.cookie_policy);
        let get = |token: String| {
            Request::get("/admin/venue-sources").header("cookie", format!("{cookie}={token}")).body(Body::empty()).unwrap()
        };

        let trader = person(&pool).await;
        let ttl = crate::sessions::SessionTtl::default();
        let session = crate::sessions::create_session(&pool, trader, crate::sessions::AuthMethod::Local, true, &ttl, None).await.unwrap();
        let res = app.clone().oneshot(get(session.plaintext)).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let check = Request::get("/admin/venue-sources/check?symbol=AAPL").body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(check).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        // The same session, once its principal is an admin, gets through.
        let admin = person(&pool).await;
        sqlx::query("INSERT INTO principal_admin (principal_id, granted_by) VALUES ($1, 'test')").bind(admin).execute(&pool).await.unwrap();
        let session = crate::sessions::create_session(&pool, admin, crate::sessions::AuthMethod::Local, true, &ttl, None).await.unwrap();
        assert_eq!(app.oneshot(get(session.plaintext)).await.unwrap().status(), StatusCode::OK);
    }
}
