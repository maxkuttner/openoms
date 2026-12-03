//! Listed contracts (options and futures): what a market lists for an
//! underlying, and the sources that can say so.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use dataprovider::{InstrumentRef, OptionKind};
use serde::{Deserialize, Serialize};

/// The kinds of contract a source can list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractKindTag {
    Options,
    Futures,
}

/// One contract as a source lists it. Options carry `right` and `strike`;
/// futures carry neither.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedContract {
    pub kind: ContractKindTag,
    pub underlying_symbol: String,
    /// The option's own root when it differs from the underlying's symbol
    /// (SPXW weeklies on SPX, adjusted AAPL1, minis). `None`: the underlying's
    /// symbol is the root. Futures leave it `None`.
    pub option_root: Option<String>,
    pub expiry: NaiveDate,
    pub right: Option<OptionKind>,
    pub strike: Option<f64>,
    pub multiplier: f64,
    /// The exchange's own symbol, when it has one apart from the OCC symbol.
    pub exchange_symbol: Option<String>,
    /// The source's own id for the contract, kept only for routing.
    pub provider_id: Option<String>,
    /// The source's own symbol for the contract, when it differs from the
    /// canonical one (IBKR's padded `SPXW  261218C05000000`), kept only for
    /// routing.
    pub provider_symbol: Option<String>,
    /// Where the source routes the contract (its own exchange code), kept only
    /// for routing and quoting through it. `None`: its default.
    pub provider_exchange: Option<String>,
    /// The contract's minimum price step, when the source states it (futures;
    /// options tick in cents).
    pub tick_size: Option<f64>,
    /// The last trading instant, when the source states it; otherwise the
    /// expiry sweep derives it from the venue calendar.
    pub expires_at: Option<DateTime<Utc>>,
}

/// A product's list of contracts.
#[async_trait]
pub trait ContractSource: Send + Sync {
    /// The code of the product this source belongs to.
    fn product(&self) -> &'static str;

    /// The kinds of contract it can list.
    fn kinds(&self) -> &'static [ContractKindTag];

    /// Whether it can list `kind` on `market_venue` at all. A source that
    /// lists a kind on some markets only (IBKR: options on the US options
    /// market alone) says no for the others, so they read "no source"
    /// instead of failing on every load.
    fn lists(&self, market_venue: &str, kind: ContractKindTag) -> bool;

    /// The contracts `market_venue` lists of `kind` on `underlying`.
    /// `Ok(vec![])` means the market lists none. For futures, `underlying`
    /// names the futures root: its `symbol` is the root code (a root is not
    /// an instrument, so its `id` is 0).
    async fn list(&self, market_venue: &str, kind: ContractKindTag, underlying: &InstrumentRef) -> Result<Vec<ListedContract>, String>;
}

/// The contract sources currently live, by product code. Cheap to clone.
#[derive(Clone, Default)]
pub struct ContractSources(Arc<RwLock<HashMap<&'static str, Arc<dyn ContractSource>>>>);

impl ContractSources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register (or replace) the source for its product.
    pub fn set(&self, source: Arc<dyn ContractSource>) {
        self.0.write().unwrap().insert(source.product(), source);
    }

    /// Drop the source for `product`.
    pub fn remove(&self, product: &str) {
        self.0.write().unwrap().remove(product);
    }

    pub fn get(&self, product: &str) -> Option<Arc<dyn ContractSource>> {
        self.0.read().unwrap().get(product).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    #[async_trait]
    impl ContractSource for Fake {
        fn product(&self) -> &'static str {
            "FAKE"
        }
        fn kinds(&self) -> &'static [ContractKindTag] {
            &[ContractKindTag::Options]
        }
        fn lists(&self, _: &str, kind: ContractKindTag) -> bool {
            kind == ContractKindTag::Options
        }
        async fn list(&self, _: &str, _: ContractKindTag, _: &InstrumentRef) -> Result<Vec<ListedContract>, String> {
            Ok(vec![])
        }
    }

    #[test]
    fn registry_get_set_remove() {
        let sources = ContractSources::new();
        assert!(sources.get("FAKE").is_none());
        sources.set(Arc::new(Fake));
        assert_eq!(sources.get("FAKE").unwrap().kinds(), &[ContractKindTag::Options]);
        sources.remove("FAKE");
        assert!(sources.get("FAKE").is_none());
    }
}
