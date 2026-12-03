//! Listed contracts (options and futures) for an underlying.
//! A `ContractSource` lists them. `ContractSources` is the registry of sources.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use dataprovider::{InstrumentRef, OptionKind};
use serde::{Deserialize, Serialize};

/// The kinds of contract that a source can list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractKindTag {
    Options,
    Futures,
}

/// One contract as a source lists it.
/// Options have `right` and `strike`. Futures have neither.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedContract {
    pub kind: ContractKindTag,
    pub underlying_symbol: String,
    /// The option's own root, when it differs from the underlying's symbol.
    /// Examples: SPXW weeklies on SPX, adjusted AAPL1, minis.
    /// `None` means the underlying's symbol is the root. Futures use `None`.
    pub option_root: Option<String>,
    pub expiry: NaiveDate,
    pub right: Option<OptionKind>,
    pub strike: Option<f64>,
    pub multiplier: f64,
    /// The exchange's symbol, if it has one besides the OCC symbol.
    pub exchange_symbol: Option<String>,
    /// The source's id for the contract. Routing uses it and nothing else.
    pub provider_id: Option<String>,
    /// The source's symbol for the contract, when it differs from the canonical one.
    /// Example: IBKR's padded `SPXW  261218C05000000`. Routing uses it and nothing else.
    pub provider_symbol: Option<String>,
    /// The exchange code where the source routes the contract.
    /// Routing and quoting through the source use it. `None` means the source default.
    pub provider_exchange: Option<String>,
    /// The minimum price step, if the source states it.
    /// Futures state it. Options tick in cents.
    pub tick_size: Option<f64>,
    /// The last trading instant, if the source states it.
    /// If not, the expiry sweep derives it from the venue calendar.
    pub expires_at: Option<DateTime<Utc>>,
}

/// A product's source of listed contracts.
#[async_trait]
pub trait ContractSource: Send + Sync {
    /// The code of the product that owns this source.
    fn product(&self) -> &'static str;

    /// The kinds of contract that it can list.
    fn kinds(&self) -> &'static [ContractKindTag];

    /// Whether the source can list `kind` on `market_venue` at all.
    /// A source that lists a kind on some markets only returns false for the others.
    /// Example: IBKR lists options on the US options market only.
    /// Callers then see "no source" and do not fail on every load.
    fn lists(&self, market_venue: &str, kind: ContractKindTag) -> bool;

    /// The contracts of `kind` that `market_venue` lists on `underlying`.
    /// `Ok(vec![])` means the market lists none.
    /// For futures, `underlying` names the futures root. Its `symbol` is the root code.
    /// A root is not an instrument, so its `id` is 0.
    async fn list(&self, market_venue: &str, kind: ContractKindTag, underlying: &InstrumentRef) -> Result<Vec<ListedContract>, String>;
}

/// The active contract sources, by product code. Cloning is cheap.
#[derive(Clone, Default)]
pub struct ContractSources(Arc<RwLock<HashMap<&'static str, Arc<dyn ContractSource>>>>);

impl ContractSources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the source for its product. It replaces an existing one.
    pub fn set(&self, source: Arc<dyn ContractSource>) {
        self.0.write().unwrap().insert(source.product(), source);
    }

    /// Removes the source for `product`.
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
