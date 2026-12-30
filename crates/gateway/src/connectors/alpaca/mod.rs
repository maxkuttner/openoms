pub mod adapter;
pub mod contracts;
pub mod feed;
pub mod stream;

use futures_util::future::BoxFuture;

use crate::verify::TestOutcome;
use std::sync::Arc;

use crate::credentials::BrokerCredentials;
use crate::connectors::RegistrationDeps;

use super::{checked, typed, Connected};
use crate::credentials::Shown::{Hidden, Tail};
use crate::venue::{environments, field, Venue, DOCS};

use super::{Connector, Manifest, QuoteScope};
use crate::md::plans::{Detected, Level, Plan};
use crate::md::products::ALPACA_MICS;

pub struct Alpaca;

/// The dedup key of one fill, the same from the stream and from the activities
/// pull: the order's id plus its cumulative filled quantity after the fill.
/// Parsed and printed as a number so "10" and "10.000" are one key.
pub(crate) fn fill_exec_id(order_id: &str, cum_qty: f64) -> String {
    format!("{order_id}:{cum_qty}")
}

static MANIFEST: Manifest = Manifest {
    code: "ALPACA",
    credential_kind: "Alpaca",
    venue,
    field_types: &[],
    redaction: &[("key", Tail), ("secret", Hidden)],
    live_only: false,
    universe: true,
    quotes: QuoteScope::NonCrypto,
    exec_stream: true,
    session_bound: false,
    price_band_exempt: false,
    per_currency_notional: false,
    multi_account: false,
    instrument_classes: &["SPOT","OPTION"],
    // Equity takes all four. Crypto has no plain stop, and a stop takes day or gtc only: the adapter refuses those.
    native_order_types: super::MARKET_LIMIT_STOPS,
    native_contingencies: &[crate::runtime::Contingency::Bracket, crate::runtime::Contingency::Oco],
    order_flags: super::NO_FLAGS,
    validate: super::no_validation,
};

const DATA_BASE: &str = "https://data.alpaca.markets";

static PLANS: [Plan; 2] = [
    Plan { id: "basic", label: "Basic (IEX)", grants: &[(ALPACA_MICS, Level::OtherMarket)] },
    Plan { id: "algo_trader_plus", label: "Algo Trader Plus (SIP)", grants: &[(ALPACA_MICS, Level::Realtime)] },
];

/// Probe SIP access at `data_base` under the credential-test timeout. A
/// transport error or timeout is `Err` before the classifier ever runs.
async fn detect_at(data_base: &str, adapter: &adapter::AlpacaAdapter) -> Result<Detected, String> {
    let (status, body) = tokio::time::timeout(crate::verify::TEST_TIMEOUT, adapter.probe_sip(data_base))
        .await
        .map_err(|_| "Alpaca data API timed out".to_string())??;
    let id = adapter::classify_sip_probe(status, &body)?;
    let plan = PLANS.iter().find(|p| p.id == id).ok_or_else(|| format!("unknown plan {id}"))?;
    let grants = plan.grants.iter().flat_map(|(mics, l)| mics.iter().map(move |m| (m.to_string(), *l))).collect();
    let reason = if id == "basic" {
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_string))
            .unwrap_or(body);
        format!("Alpaca refused SIP: {msg}")
    } else {
        "SIP quote allowed".to_string()
    };
    Ok(Detected { plan: Some(plan.id), grants, reason })
}

impl Connector for Alpaca {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }

    fn connect(&self, env: &'static str, creds: &BrokerCredentials, _: &RegistrationDeps) -> Result<Connected, String> {
        let c: crate::connectors::alpaca::adapter::AlpacaCredentials = typed(creds, MANIFEST.credential_kind)?;
        let adapter = Arc::new(crate::connectors::alpaca::adapter::AlpacaAdapter::new(c.key.clone(), c.secret.clone(), env));
        // The market-data feed reads US stock prices on these keys.
        feed::remember_keys(env, c.key.clone(), c.secret.clone());
        // Venue events only: the reconciler books every fill (exactly once,
        // through ingest) and pulls what the stream missed.
        Ok(Connected {
            source: Some(adapter.clone()),
            adapter,
            venue_stream: Some(Arc::new(move |health, tx| {
                Box::pin(crate::connectors::alpaca::stream::run(env, c.key.clone(), c.secret.clone(), health, tx))
            })),
        })
    }

    /// SIP quotes, closes and bars for US stocks, while any Alpaca connection is registered.
    fn connection_feed(&self) -> Option<super::ConnectionFeed> {
        Some(super::ConnectionFeed {
            label: feed::LABEL,
            stream_code: feed::STREAM_CODE,
            scope: "QUOTES",
            quotes: || Arc::new(feed::AlpacaQuotes),
            symbology: Some(&feed::AlpacaQuotes),
            closes: || Arc::new(feed::AlpacaCloses::new()),
            bars: || Arc::new(feed::AlpacaBars::new()),
            stopped: feed::forget_keys,
        })
    }

    /// `GET /v2/account`: lightweight, read-only, sub-second. `env` must be the
    /// connection's own — the adapter picks the live endpoint only for exactly
    /// "LIVE", so a live key tested as PAPER would be refused though valid.
    fn verify<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> BoxFuture<'a, TestOutcome> {
        Box::pin(async move {
            let c: crate::connectors::alpaca::adapter::AlpacaCredentials = match typed(creds, MANIFEST.credential_kind) {
                Ok(c) => c,
                Err(e) => return TestOutcome::Failed(e),
            };
            let adapter = crate::connectors::alpaca::adapter::AlpacaAdapter::new(c.key, c.secret, env);
            checked("Alpaca", adapter.get_account(), |_| TestOutcome::Passed).await
        })
    }

    fn data_plans(&self) -> &'static [Plan] {
        &PLANS
    }

    /// Paper and live keys both read market data from `data.alpaca.markets`.
    fn detect_plan<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> Option<BoxFuture<'a, Result<Detected, String>>> {
        Some(Box::pin(async move {
            let c: adapter::AlpacaCredentials = typed(creds, MANIFEST.credential_kind)?;
            detect_at(DATA_BASE, &adapter::AlpacaAdapter::new(c.key, c.secret, env)).await
        }))
    }

    fn universe_provider(&self, env: &str, creds: &BrokerCredentials) -> Result<Box<dyn crate::adapter::InstrumentProvider>, String> {
        let c: crate::connectors::alpaca::adapter::AlpacaCredentials = typed(creds, MANIFEST.credential_kind)?;
        Ok(Box::new(crate::connectors::alpaca::adapter::AlpacaAdapter::new(c.key, c.secret, env)))
    }
}

fn venue() -> Venue {
    Venue {
        code: "ALPACA",
        name: "Alpaca",
        description: "US stocks, ETFs and options",
        docs_url: format!("{DOCS}/alpaca/"),
        universe: Some("About 14,400 stocks and ETFs"),
        environments: environments(
            "paper trading account",
            Some("https://app.alpaca.markets/paper/dashboard/overview"),
            Some("https://app.alpaca.markets/brokerage/dashboard/overview"),
        ),
        fields: vec![field("key", "API key ID"), field("secret", "Secret key").secret()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adapter::classify_sip_probe;

    #[test]
    fn sip_ok_is_algo_trader_plus() {
        assert_eq!(classify_sip_probe(200, "{}"), Ok("algo_trader_plus"));
    }

    #[test]
    fn only_a_plan_refusal_means_basic() {
        let body = r#"{"message":"subscription does not permit querying recent SIP data"}"#;
        assert_eq!(classify_sip_probe(403, body), Ok("basic"));
        assert!(classify_sip_probe(401, r#"{"message":"unauthorized"}"#).is_err());
        assert!(classify_sip_probe(403, r#"{"message":"forbidden"}"#).is_err());
        assert!(classify_sip_probe(500, "boom").is_err());
    }

    #[tokio::test]
    async fn transport_error_is_err_not_basic() {
        let a = adapter::AlpacaAdapter::new("k".into(), "s".into(), "PAPER");
        // Nothing listens on port 1: connection refused, no network involved.
        let e = detect_at("http://127.0.0.1:1", &a).await.unwrap_err();
        assert!(e.contains("unreachable"), "{e}");
    }

    #[test]
    fn alpaca_declares_two_plans() {
        let plans = Alpaca.data_plans();
        assert_eq!(plans.iter().map(|p| p.id).collect::<Vec<_>>(), ["basic", "algo_trader_plus"]);
        let level = |p: &Plan| p.grants.iter().find(|(m, _)| m.contains(&"XNAS")).map(|(_, l)| *l);
        assert_eq!(level(&plans[0]), Some(Level::OtherMarket));
        assert_eq!(level(&plans[1]), Some(Level::Realtime));
    }
}
