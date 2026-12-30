//! Connectors: one module per broker. Each describes itself with a [`Manifest`].
//!
//! Central code reads what it needs from [`all()`] and never names a broker.
//! Central code means the connection form, credential handling, registration and stream restarts.
//! To add a connector, add its module here, its line in `all()`, its migration and its docs page.

use std::sync::Arc;

use dataprovider::{FeedSymbology, LiveQuoteFeed};
use futures_util::future::BoxFuture;

use crate::adapter::{BrokerAdapter, InstrumentProvider};
use crate::credentials::{BrokerCredentials, Shown};
use crate::verify::TestOutcome;
use crate::contract::EngineHandle;
use crate::stream_health::StreamHealthRegistry;
use crate::stream_health::StreamHandle;
use crate::venue::Venue;

pub mod alpaca;
pub mod binance;
pub mod bybit;
pub mod coinbase;
pub mod hyperliquid;
#[cfg(feature = "fix")]
pub mod ibkr;
pub mod ibkr_tws;
pub mod okx;

/// The type of a non-text credential field in the stored JSON.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FieldType {
    Port,
    Bool { default: bool },
}

/// The instruments for which the broker can supply daily stats.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum QuoteScope {
    /// The connector does not supply daily stats.
    None,
    /// Only the instruments of its own venue (a crypto exchange).
    OwnVenue,
    /// Every venue that no other connector quotes as its own (Alpaca: the equity MICs).
    NonCrypto,
}

pub struct Manifest {
    /// `broker_connection.broker_code`.
    pub code: &'static str,
    /// The stored credential's `kind` tag.
    pub credential_kind: &'static str,
    /// The connector's entry in the cockpit's venue list.
    pub venue: fn() -> Venue,
    /// The fields that are not plain text (port numbers, flags). All other fields are text.
    pub field_types: &'static [(&'static str, FieldType)],
    /// How the UI may show each stored field, in display order.
    pub redaction: &'static [(&'static str, Shown)],
    /// The broker has no paper environment, so any non-LIVE connection would trade real money.
    pub live_only: bool,
    /// The broker has an instrument universe to load.
    pub universe: bool,
    pub quotes: QuoteScope,
    /// The connector runs an execution stream apart from its adapter (REST connectors).
    /// The OMS stops that stream when the connection goes away.
    pub exec_stream: bool,
    /// The session owns a running logon (FIX).
    /// A credential change needs a restart. On reload, the OMS keeps the running adapter.
    /// This is the default for `Connector::session_bound`.
    /// A connector that picks its transport per environment answers there instead.
    pub session_bound: bool,
    /// Skips the strategy price band.
    /// The venue has no reference price (no quotes) for the band to compare against.
    /// Every other venue refuses a banded limit order that has no reference price.
    pub price_band_exempt: bool,
    /// A USD notional default does not refuse an order quoted in another currency.
    /// The OMS drops the default. Only a limit in the instrument's own currency applies.
    /// This applies on this venue only. Every other venue refuses such an order.
    pub per_currency_notional: bool,
    /// One credential reaches several venue accounts (IBKR).
    /// So every venue event names its account.
    pub multi_account: bool,
    /// The `instrument.instrument_class` values that this connector can trade.
    /// Order entry refuses any other.
    pub instrument_classes: &'static [&'static str],
    /// The order types the venue holds itself. The OMS never simulates one the venue lacks.
    pub native_order_types: &'static [crate::runtime::OrderType],
    /// The groups the venue holds itself (bracket, OCO). The OMS links any other group.
    pub native_contingencies: &'static [crate::runtime::Contingency],
    /// The order flags (reduce-only, post-only) the venue takes. Order entry refuses any other.
    pub order_flags: &'static [crate::runtime::OrderFlag],
    /// A save-time check of the whole credential for the connection's environment.
    /// It goes beyond each field's type. On error it returns the field to flag and the reason.
    /// Most connectors use [`no_validation`].
    pub validate: fn(&BrokerCredentials, &str) -> Result<(), (&'static str, String)>,
}

/// Native order types of a venue with market and limit orders only.
pub const MARKET_LIMIT: &[crate::runtime::OrderType] = &[crate::runtime::OrderType::Market, crate::runtime::OrderType::Limit];

/// Native order types of a venue that also holds stop and stop-limit orders.
pub const MARKET_LIMIT_STOPS: &[crate::runtime::OrderType] = &[
    crate::runtime::OrderType::Market,
    crate::runtime::OrderType::Limit,
    crate::runtime::OrderType::Stop,
    crate::runtime::OrderType::StopLimit,
];

/// No order flags.
pub const NO_FLAGS: &[crate::runtime::OrderFlag] = &[];

/// No native groups.
pub const NO_GROUPS: &[crate::runtime::Contingency] = &[];

/// A [`Manifest::validate`] for a connector whose fields need no cross-check.
pub fn no_validation(_: &BrokerCredentials, _: &str) -> Result<(), (&'static str, String)> {
    Ok(())
}

/// What FIX starters and new adapters need besides the credential.
/// `serve()` builds it once and passes it to every `build_registry` call.
/// So all callers share one stream-health registry and one order engine.
pub struct RegistrationDeps {
    pub stream_health: StreamHealthRegistry,
    pub engine: EngineHandle,
}

/// Starts one venue-event stream. The OMS calls it again on every restart.
/// The stream sends its events to the connection's reconciler, not straight to the engine.
pub type VenueStream =
    Arc<dyn Fn(StreamHandle, tokio::sync::mpsc::Sender<crate::venue_event::VenueEvent>) -> BoxFuture<'static, ()> + Send + Sync>;

/// A live quote source that the OMS drives. It knows what it can price and how to stream it.
pub trait QuoteSource: LiveQuoteFeed + FeedSymbology {}
impl<T: LiveQuoteFeed + FeedSymbology> QuoteSource for T {}

/// A venue's public quote feed.
/// It needs no credential and runs for the life of the process.
/// It prices the held instruments that it covers.
/// The OMS drives it, because the database knows what is held.
pub struct PublicFeed {
    pub symbology: &'static dyn FeedSymbology,
    /// The supervisor's name in the stream registry, for example "OKX/SPOT".
    pub label: &'static str,
    pub source: fn() -> Arc<dyn QuoteSource>,
}

/// Market data that a connector serves while any of its connections is registered.
/// It runs over whichever session is up, not one feed per connection.
/// It has a quote feed (run on the market data gateway), a close source and a bar source.
pub struct ConnectionFeed {
    /// The supervisor's name in the stream registry and logs.
    pub label: &'static str,
    /// The `StreamRegistry` key of the running feed.
    pub stream_code: &'static str,
    /// The stream-health scope that goes with the connector's code (for example "QUOTES").
    pub scope: &'static str,
    pub quotes: fn() -> Arc<dyn QuoteSource>,
    /// The feed's symbology, for callers that hold only a product code (the source board, preflight).
    /// `None` when the symbology needs the running session.
    pub symbology: Option<&'static dyn dataprovider::FeedSymbology>,
    pub closes: fn() -> Arc<dyn crate::md::closes::CloseSource>,
    pub bars: fn() -> Arc<dyn crate::md::bars::BarSource>,
    /// Runs when the feed stops, because no connection is left.
    /// It clears the per-listing state that the feed reported.
    /// Stale state would name a listing that has no price.
    pub stopped: fn(),
}

/// The result of connecting one configured connection.
pub struct Connected {
    pub adapter: Arc<dyn BrokerAdapter>,
    /// The pull side of execution reconciliation. `None` until the connector has one.
    pub source: Option<Arc<dyn crate::venue_event::ExecutionSource>>,
    /// The sink-based stream that pairs with `source`.
    pub venue_stream: Option<VenueStream>,
}

pub trait Connector: Send + Sync {
    fn manifest(&self) -> &'static Manifest;

    /// Builds the adapter for one connection, and starts a FIX session if needed.
    /// `Err` is the reason that the OMS reports the connection as failed.
    fn connect(&self, env: &'static str, creds: &BrokerCredentials, deps: &RegistrationDeps) -> Result<Connected, String>;

    /// Whether a connection in `env` owns a running logon.
    /// The OMS cannot swap such a logon while it runs (see `Manifest::session_bound`).
    fn session_bound(&self, _env: &str) -> bool {
        self.manifest().session_bound
    }

    /// Checks a credential against the venue before the OMS saves it, when the check is cheap and has no side effects.
    fn verify<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> BoxFuture<'a, TestOutcome>;

    /// Builds the loader of this broker's instrument universe from its stored credential.
    /// Only connectors whose manifest has `universe` implement it.
    fn universe_provider(&self, _env: &str, _creds: &BrokerCredentials) -> Result<Box<dyn InstrumentProvider>, String> {
        Err("no instrument universe to load".into())
    }

    /// The venue's public quote feed, if it has one.
    fn public_feed(&self) -> Option<PublicFeed> {
        None
    }

    /// The venue's official daily closes from public data (no credential), if it has them.
    /// The OMS registers them once at boot, for the life of the process.
    fn public_closes(&self) -> Option<Arc<dyn crate::md::closes::CloseSource>> {
        None
    }

    /// The venue's bar history from public data (no credential), if it has any.
    fn public_bars(&self) -> Option<Arc<dyn crate::md::bars::BarSource>> {
        None
    }

    /// The venue's contract lists (option chains, futures expiries) from public data, if any.
    fn contract_sources(&self) -> Vec<Arc<dyn crate::md::contracts::ContractSource>> {
        vec![]
    }

    /// Market data served over the connections' sessions, if any (see [`ConnectionFeed`]).
    fn connection_feed(&self) -> Option<ConnectionFeed> {
        None
    }

    /// The data plans that this broker sells. The plan picker shows them.
    fn data_plans(&self) -> &'static [crate::md::plans::Plan] {
        &[]
    }

    /// Finds which plan a credential is on. `None` means this connector cannot detect it.
    fn detect_plan<'a>(
        &'a self,
        _env: &'a str,
        _creds: &'a BrokerCredentials,
    ) -> Option<BoxFuture<'a, Result<crate::md::plans::Detected, String>>> {
        None
    }
}

/// Runs a verification call under the credential-test timeout and maps its outcome.
/// `provider` names the broker in the timeout message.
async fn checked<T, E: std::fmt::Display>(
    provider: &str,
    call: impl std::future::Future<Output = Result<T, E>>,
    judge: impl FnOnce(T) -> TestOutcome,
) -> TestOutcome {
    match tokio::time::timeout(crate::verify::TEST_TIMEOUT, call).await {
        Ok(Ok(v)) => judge(v),
        Ok(Err(e)) => TestOutcome::Failed(e.to_string()),
        Err(_) => crate::verify::timed_out(provider),
    }
}

/// A FIX credential is checked by logging on.
/// Only the one running session per connection may log on, so the OMS tries nothing before save.
const FIX_NOT_TESTABLE: TestOutcome =
    TestOutcome::NotTestable(std::borrow::Cow::Borrowed("FIX credentials are validated at session logon, not before save"));

/// Reads a connector's typed credential. Errors use the wording of a failed connection.
/// It refuses a credential of another kind, even when its fields fit, because it is another venue's key.
fn typed<T: serde::de::DeserializeOwned>(creds: &BrokerCredentials, kind: &str) -> Result<T, String> {
    if creds.kind != kind {
        return Err(format!("a {} credential is not a {kind} credential", creds.kind));
    }
    creds.parse().map_err(|e| format!("credential fields do not match their kind: {e}"))
}

/// The `StreamRegistry` key for one connection's execution stream.
/// It always contains ':', which no connection code has, so it never collides with a feed entry.
pub fn exec_stream_code(code: &str, env: &str) -> String {
    format!("{}-{}:exec", code.to_lowercase(), env.to_lowercase())
}

/// Every connector, in the order that the cockpit lists them.
pub fn all() -> &'static [&'static dyn Connector] {
    #[cfg(feature = "fix")]
    return &[&alpaca::Alpaca, &binance::Binance, &bybit::Bybit, &coinbase::Coinbase, &okx::Okx, &hyperliquid::Hyperliquid, &ibkr_tws::IbkrTws, &ibkr::Ibkr];
    #[cfg(not(feature = "fix"))]
    return &[&alpaca::Alpaca, &binance::Binance, &bybit::Bybit, &coinbase::Coinbase, &okx::Okx, &hyperliquid::Hyperliquid, &ibkr_tws::IbkrTws];
}

pub fn by_code(code: &str) -> Option<&'static dyn Connector> {
    all().iter().copied().find(|c| c.manifest().code == code)
}

pub fn by_credential_kind(kind: &str) -> Option<&'static dyn Connector> {
    all().iter().copied().find(|c| c.manifest().credential_kind == kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each crypto exchange's public daily candles are its closes, under its own product code.
    #[test]
    fn every_public_feed_venue_has_public_closes_under_its_code() {
        for c in all() {
            let m = c.manifest();
            match (c.public_feed(), c.public_closes()) {
                (Some(_), Some(closes)) => assert_eq!(closes.product(), m.code),
                (None, None) => {}
                _ => panic!("{}: a public feed and public closes go together", m.code),
            }
        }
    }

    #[test]
    fn manifests_list_only_the_stops_the_venue_holds() {
        use crate::runtime::OrderType::{Stop, StopLimit};
        for c in all() {
            let m = c.manifest();
            let held = (m.native_order_types.contains(&Stop), m.native_order_types.contains(&StopLimit));
            let want = match m.code {
                "IBKR_TWS" | "ALPACA" | "HYPERLIQUID" => (true, true),
                "BINANCE" => (false, true),
                _ => (false, false),
            };
            assert_eq!(held, want, "{}", m.code);
        }
    }

    #[test]
    fn manifests_list_the_groups_the_venue_holds() {
        use crate::runtime::Contingency::{Bracket, Oco};
        for c in all() {
            let m = c.manifest();
            let want: &[_] = match m.code {
                "IBKR_TWS" | "ALPACA" => &[Bracket, Oco],
                "BINANCE" => &[Oco],
                _ => &[],
            };
            assert_eq!(m.native_contingencies, want, "{}", m.code);
        }
    }

    #[test]
    fn manifest_multi_account_only_ibkr() {
        for c in all() {
            let m = c.manifest();
            assert_eq!(m.multi_account, matches!(m.code, "IBKR" | "IBKR_TWS"), "{}", m.code);
        }
    }

    /// `GET /admin/venues` drives the cockpit's connection form.
    /// Its output must match the golden file byte for byte.
    /// The no-FIX build omits IBKR on purpose, so that build compares only the venues it has.
    #[test]
    fn venues_json_is_unchanged() {
        let golden: serde_json::Value = serde_json::from_str(include_str!("testdata/venues.json")).unwrap();
        let actual: serde_json::Value =
            serde_json::to_value(all().iter().map(|c| (c.manifest().venue)()).collect::<Vec<_>>()).unwrap();
        let expected = if cfg!(feature = "fix") {
            golden
        } else {
            let codes: Vec<&str> = actual
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["code"].as_str())
                .collect();
            serde_json::Value::Array(
                golden
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["code"].as_str().is_some_and(|c| codes.contains(&c)))
                    .cloned()
                    .collect(),
            )
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn every_public_feed_keeps_its_label() {
        let labels: Vec<&str> = all().iter().filter_map(|c| c.public_feed()).map(|f| f.label).collect();
        assert_eq!(labels, ["BINANCE/SPOT", "BYBIT/SPOT", "COINBASE/SPOT", "OKX/SPOT", "HYPERLIQUID/PERP"]);
    }

    /// A credential stored under another broker's row must not work as this broker's key.
    /// This holds even when its fields fit: an OKX key has every field that a Bybit key has.
    #[test]
    fn a_credential_of_another_kind_is_refused() {
        let okx = BrokerCredentials::from_typed(
            "Okx",
            &crate::connectors::okx::adapter::OkxCredentials { api_key: "k".into(), api_secret: "s".into(), passphrase: "p".into() },
        );
        let bybit = by_code("BYBIT").unwrap();
        assert!(bybit.universe_provider("PAPER", &okx).is_err());
    }

    #[test]
    fn codes_and_kinds_are_unique() {
        let mut codes: Vec<_> = all().iter().map(|c| c.manifest().code).collect();
        let mut kinds: Vec<_> = all().iter().map(|c| c.manifest().credential_kind).collect();
        let n = codes.len();
        codes.sort_unstable();
        codes.dedup();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!((codes.len(), kinds.len()), (n, n));
    }

    #[test]
    fn every_connector_is_found_by_its_code_and_kind() {
        for c in all() {
            let m = c.manifest();
            assert_eq!(by_code(m.code).unwrap().manifest().code, m.code);
            assert_eq!(by_credential_kind(m.credential_kind).unwrap().manifest().code, m.code);
            assert_eq!((m.venue)().code, m.code, "a manifest and its venue name the same broker");
        }
        assert!(by_code("NASDAQ").is_none());
    }
}
