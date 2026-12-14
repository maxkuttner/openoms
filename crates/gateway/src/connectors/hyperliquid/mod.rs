//! Hyperliquid: USDC-settled perpetuals of the first perp dex, traded with an API wallet.

pub mod adapter;
pub mod feed;
pub mod sign;
pub mod stream;

use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::{checked, typed, Connected, Connector, Manifest, PublicFeed, QuoteScope};
use crate::connectors::RegistrationDeps;
use crate::credentials::BrokerCredentials;
use crate::credentials::Shown::{Clear, Hidden};
use crate::venue::{environments, field, Venue, DOCS};
use crate::verify::TestOutcome;
use adapter::{HyperliquidAdapter, HyperliquidCredentials};

pub struct Hyperliquid;

static MANIFEST: Manifest = Manifest {
    code: "HYPERLIQUID",
    credential_kind: HyperliquidCredentials::KIND,
    venue,
    field_types: &[],
    redaction: &[("account_address", Clear), ("agent_private_key", Hidden)],
    live_only: false,
    universe: true,
    quotes: QuoteScope::OwnVenue,
    exec_stream: true,
    session_bound: false,
    price_band_exempt: false,
    per_currency_notional: false,
    multi_account: false,
    instrument_classes: &["PERPETUAL"],
    native_order_types: super::MARKET_LIMIT_STOPS,
    native_contingencies: super::NO_GROUPS,
    order_flags: &[crate::runtime::OrderFlag::ReduceOnly, crate::runtime::OrderFlag::PostOnly],
    validate: super::no_validation,
};

fn adapter(env: &str, creds: &BrokerCredentials) -> Result<HyperliquidAdapter, String> {
    let c: HyperliquidCredentials = typed(creds, MANIFEST.credential_kind)?;
    HyperliquidAdapter::new(&c.account_address, Some(&c.agent_private_key), env)
}

impl Connector for Hyperliquid {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }

    fn connect(&self, env: &'static str, creds: &BrokerCredentials, _: &RegistrationDeps) -> Result<Connected, String> {
        let adapter = Arc::new(adapter(env, creds)?);
        let stream_adapter = adapter.clone();
        // The stream sends venue events only; the reconciler books every fill and
        // funding payment once, through ingest, and pulls what the stream missed.
        Ok(Connected {
            source: Some(adapter.clone()),
            venue_stream: Some(Arc::new(move |health, tx| Box::pin(stream::run(env, stream_adapter.clone(), health, tx)))),
            adapter,
        })
    }

    fn public_closes(&self) -> Option<Arc<dyn crate::md::closes::CloseSource>> {
        Some(Arc::new(adapter::HyperliquidCloses::new()))
    }

    fn public_feed(&self) -> Option<PublicFeed> {
        Some(PublicFeed { symbology: &feed::HyperliquidFeed, label: "HYPERLIQUID/PERP", source: || Arc::new(feed::HyperliquidFeed) })
    }

    fn verify<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> BoxFuture<'a, TestOutcome> {
        Box::pin(async move {
            let adapter = match adapter(env, creds) {
                Ok(a) => a,
                Err(e) => return TestOutcome::Failed(e),
            };
            checked("Hyperliquid", adapter.check_credentials(), |_| TestOutcome::Passed).await
        })
    }

    fn universe_provider(&self, env: &str, creds: &BrokerCredentials) -> Result<Box<dyn crate::adapter::InstrumentProvider>, String> {
        Ok(Box::new(adapter(env, creds)?))
    }
}

fn venue() -> Venue {
    Venue {
        code: "HYPERLIQUID",
        name: "Hyperliquid",
        description: "Crypto perpetuals, settled in USDC",
        docs_url: format!("{DOCS}/hyperliquid/"),
        universe: Some("About 200 perpetuals"),
        environments: environments(
            "testnet",
            Some("https://app.hyperliquid-testnet.xyz/API"),
            Some("https://app.hyperliquid.xyz/API"),
        ),
        fields: vec![field("account_address", "Account address"), field("agent_private_key", "API wallet private key").secret()],
    }
}
