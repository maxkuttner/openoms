//! Contract routing: how a broker trades a contract that another connector listed.
//! The broker's own id for the contract is looked up when the first order for it arrives.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::NaiveDate;
use dataprovider::OptionKind;

use crate::md::contracts::ContractKindTag;

/// A contract, with the fields the broker needs to find its own id for it.
#[derive(Debug, Clone, PartialEq)]
pub struct ContractRef {
    pub market_venue: String,
    pub kind: ContractKindTag,
    pub canonical_symbol: String,
    pub underlying_symbol: String,
    pub expiry: NaiveDate,
    /// Options only.
    pub right: Option<OptionKind>,
    /// Options only.
    pub strike: Option<f64>,
    pub multiplier: f64,
}

/// What the order path needs to send an order for a contract.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokerRoute {
    pub broker_symbol: String,
    pub broker_exchange: Option<String>,
    pub native_id: Option<String>,
}

/// A broker's ability to trade contracts that another connector lists.
#[async_trait]
pub trait ContractRouting: Send + Sync {
    /// The code of the broker that owns this routing.
    fn broker_code(&self) -> &'static str;

    /// Whether the broker trades `kind` contracts on this market venue.
    fn trades(&self, market_venue: &str, kind: ContractKindTag) -> bool;

    /// Finds the broker's handle for the contract.
    async fn route(&self, contract: &ContractRef) -> Result<BrokerRoute, String>;
}

/// The active contract routings, by broker code. Cloning is cheap.
#[derive(Clone, Default)]
pub struct ContractRoutes(Arc<RwLock<HashMap<&'static str, Arc<dyn ContractRouting>>>>);

impl ContractRoutes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the routing for its broker. It replaces an existing one.
    pub fn set(&self, routing: Arc<dyn ContractRouting>) {
        self.0.write().unwrap().insert(routing.broker_code(), routing);
    }

    /// Removes the routing for `broker_code`.
    pub fn remove(&self, broker_code: &str) {
        self.0.write().unwrap().remove(broker_code);
    }

    pub fn get(&self, broker_code: &str) -> Option<Arc<dyn ContractRouting>> {
        self.0.read().unwrap().get(broker_code).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    #[async_trait]
    impl ContractRouting for Fake {
        fn broker_code(&self) -> &'static str {
            "FAKEBROKER"
        }
        fn trades(&self, _: &str, kind: ContractKindTag) -> bool {
            kind == ContractKindTag::Options
        }
        async fn route(&self, c: &ContractRef) -> Result<BrokerRoute, String> {
            Ok(BrokerRoute { broker_symbol: c.canonical_symbol.clone(), broker_exchange: None, native_id: None })
        }
    }

    #[test]
    fn routing_registry_get_set_remove() {
        let routes = ContractRoutes::new();
        assert!(routes.get("FAKEBROKER").is_none());
        routes.set(Arc::new(Fake));
        assert!(routes.get("FAKEBROKER").unwrap().trades("X", ContractKindTag::Options));
        assert!(!routes.get("FAKEBROKER").unwrap().trades("X", ContractKindTag::Futures));
        routes.remove("FAKEBROKER");
        assert!(routes.get("FAKEBROKER").is_none());
    }
}
