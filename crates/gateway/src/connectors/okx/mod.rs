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

pub struct Okx;

/// The dedup key of one OKX fill, the same from the orders stream and the
/// fills pull: `tradeId` is per instrument, and on a self-trade both sides
/// share one, so the key is `{instId}:{tradeId}:{B|S}`.
pub(crate) fn fill_exec_id(inst_id: &str, trade_id: &str, buy: bool) -> String {
    format!("{inst_id}:{trade_id}:{}", if buy { "B" } else { "S" })
}

static MANIFEST: Manifest = Manifest {
    code: "OKX",
    credential_kind: "Okx",
    venue,
    field_types: &[],
    redaction: &[("api_key", Hidden), ("api_secret", Hidden), ("passphrase", Hidden)],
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

impl Connector for Okx {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }

    fn connect(&self, env: &'static str, creds: &BrokerCredentials, _: &RegistrationDeps) -> Result<Connected, String> {
        let c: crate::connectors::okx::adapter::OkxCredentials = typed(creds, MANIFEST.credential_kind)?;
        let adapter = Arc::new(crate::connectors::okx::adapter::OkxAdapter::new(c.api_key, c.api_secret, c.passphrase, env));
        let stream_adapter = adapter.clone();
        // Venue events only: the reconciler books every fill (exactly once,
        // through ingest) and pulls what the stream missed.
        Ok(Connected {
            source: Some(adapter.clone()),
            venue_stream: Some(Arc::new(move |health, tx| {
                Box::pin(crate::connectors::okx::stream::run(env, stream_adapter.clone(), health, tx))
            })),
            adapter,
        })
    }

    fn public_closes(&self) -> Option<Arc<dyn crate::md::closes::CloseSource>> {
        Some(Arc::new(crate::connectors::okx::adapter::OkxCloses::new()))
    }

    fn public_feed(&self) -> Option<PublicFeed> {
        Some(PublicFeed {
            symbology: &crate::connectors::okx::feed::OkxFeed,
            label: "OKX/SPOT",
            source: || Arc::new(crate::connectors::okx::feed::OkxFeed),
        })
    }

    fn verify<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> BoxFuture<'a, TestOutcome> {
        Box::pin(async move {
            let c: crate::connectors::okx::adapter::OkxCredentials = match typed(creds, MANIFEST.credential_kind) {
                Ok(c) => c,
                Err(e) => return TestOutcome::Failed(e),
            };
            let adapter = crate::connectors::okx::adapter::OkxAdapter::new(c.api_key, c.api_secret, c.passphrase, env);
            checked("OKX", adapter.key_permissions(), |perm| judge_okx_permissions(&perm)).await
        })
    }

    fn universe_provider(&self, env: &str, creds: &BrokerCredentials) -> Result<Box<dyn crate::adapter::InstrumentProvider>, String> {
        let c: crate::connectors::okx::adapter::OkxCredentials = typed(creds, MANIFEST.credential_kind)?;
        Ok(Box::new(crate::connectors::okx::adapter::OkxAdapter::new(c.api_key, c.api_secret, c.passphrase, env)))
    }
}

fn venue() -> Venue {
    Venue {
        code: "OKX",
        name: "OKX",
        description: "Crypto spot pairs",
        docs_url: format!("{DOCS}/okx/"),
        universe: Some("About 700 spot pairs"),
        // Demo Trading keys are made in the same account, under Demo Trading.
        environments: environments(
            "demo trading",
            Some("https://www.okx.com/account/my-api"),
            Some("https://www.okx.com/account/my-api"),
        ),
        fields: vec![
            field("api_key", "API key").secret(),
            field("api_secret", "API secret").secret(),
            field("passphrase", "Passphrase").secret(),
        ],
    }
}

/// An OKX key is fit for the OMS when it can trade and cannot withdraw — the
/// same rule as Coinbase. `perm` is a comma list such as "read_only,trade".
fn judge_okx_permissions(perm: &str) -> TestOutcome {
    let has = |p: &str| perm.split(',').any(|x| x.trim() == p);
    if has("withdraw") {
        TestOutcome::Failed("the key can withdraw funds; create one with Read and Trade permissions only".into())
    } else if !has("trade") {
        TestOutcome::Failed("the key cannot trade; give it the Trade permission".into())
    } else {
        TestOutcome::Passed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_okx_key_must_trade_and_must_not_withdraw() {
        assert_eq!(judge_okx_permissions("read_only,trade"), TestOutcome::Passed);
        assert!(matches!(judge_okx_permissions("read_only,withdraw,trade"), TestOutcome::Failed(m) if m.contains("withdraw")));
        assert!(matches!(judge_okx_permissions("read_only"), TestOutcome::Failed(m) if m.contains("trade")));
    }
}
