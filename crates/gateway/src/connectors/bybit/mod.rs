pub mod adapter;
pub mod stream;
pub mod feed;

use futures_util::future::BoxFuture;

use crate::verify::TestOutcome;
use std::sync::Arc;

use crate::credentials::BrokerCredentials;
use crate::connectors::RegistrationDeps;

use super::{checked, typed, Connected, PublicFeed};
use crate::credentials::Shown::Hidden;
use crate::venue::{environments, field, Venue, DOCS};

use super::{Connector, Manifest, QuoteScope};

pub struct Bybit;

static MANIFEST: Manifest = Manifest {
    code: "BYBIT",
    credential_kind: "Bybit",
    venue,
    field_types: &[],
    redaction: &[("api_key", Hidden), ("api_secret", Hidden)],
    live_only: false,
    universe: true,
    quotes: QuoteScope::OwnVenue,
    exec_stream: true,
    session_bound: false,
    price_band_exempt: false,
    per_currency_notional: false,
    multi_account: false,
    instrument_classes: &["SPOT"],
    native_order_types: super::MARKET_LIMIT,
    native_contingencies: super::NO_GROUPS,
    order_flags: super::NO_FLAGS,
    validate: super::no_validation,
};

impl Connector for Bybit {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }

    fn connect(&self, env: &'static str, creds: &BrokerCredentials, _: &RegistrationDeps) -> Result<Connected, String> {
        let c: crate::connectors::bybit::adapter::BybitCredentials = typed(creds, MANIFEST.credential_kind)?;
        let adapter = Arc::new(crate::connectors::bybit::adapter::BybitAdapter::new(c.api_key, c.api_secret, env));
        let stream_adapter = adapter.clone();
        // The stream sends venue events only.
        // The reconciler books every fill exactly once, through ingest, and pulls what the stream missed.
        Ok(Connected {
            source: Some(adapter.clone()),
            venue_stream: Some(Arc::new(move |health, tx| {
                Box::pin(crate::connectors::bybit::stream::run(env, stream_adapter.clone(), health, tx))
            })),
            adapter,
        })
    }

    fn public_closes(&self) -> Option<Arc<dyn crate::md::closes::CloseSource>> {
        Some(Arc::new(crate::connectors::bybit::adapter::BybitCloses::new()))
    }

    fn public_feed(&self) -> Option<PublicFeed> {
        Some(PublicFeed {
            symbology: &crate::connectors::bybit::feed::BybitFeed,
            label: "BYBIT/SPOT",
            source: || Arc::new(crate::connectors::bybit::feed::BybitFeed),
        })
    }

    fn verify<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> BoxFuture<'a, TestOutcome> {
        Box::pin(async move {
            let c: crate::connectors::bybit::adapter::BybitCredentials = match typed(creds, MANIFEST.credential_kind) {
                Ok(c) => c,
                Err(e) => return TestOutcome::Failed(e),
            };
            let adapter = crate::connectors::bybit::adapter::BybitAdapter::new(c.api_key, c.api_secret, env);
            checked("Bybit", adapter.api_key_info(), |_| TestOutcome::Passed).await
        })
    }

    fn universe_provider(&self, env: &str, creds: &BrokerCredentials) -> Result<Box<dyn crate::adapter::InstrumentProvider>, String> {
        let c: crate::connectors::bybit::adapter::BybitCredentials = typed(creds, MANIFEST.credential_kind)?;
        Ok(Box::new(crate::connectors::bybit::adapter::BybitAdapter::new(c.api_key, c.api_secret, env)))
    }
}

fn venue() -> Venue {
    Venue {
        code: "BYBIT",
        name: "Bybit",
        description: "Crypto spot pairs",
        docs_url: format!("{DOCS}/bybit/"),
        universe: Some("About 800 spot pairs"),
        environments: environments(
            "spot testnet",
            Some("https://testnet.bybit.com/app/user/api-management"),
            Some("https://www.bybit.com/app/user/api-management"),
        ),
        fields: vec![field("api_key", "API key").secret(), field("api_secret", "API secret").secret()],
    }
}
