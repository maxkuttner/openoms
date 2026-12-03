//! Alpaca as a contract source (US options on OPRA, from its option-contracts
//! API) and as contract routing (Alpaca trades an option by its OCC symbol).

use async_trait::async_trait;
use dataprovider::{InstrumentRef, OptionKind};

use super::adapter::AlpacaAdapter;
use crate::md::contracts::{ContractKindTag, ContractSource, ListedContract};
use crate::md::occ;
use crate::routing::{BrokerRoute, ContractRef, ContractRouting};

/// The product and broker code.
const CODE: &str = "ALPACA";
/// The only market Alpaca lists and trades options on.
const US_OPTIONS: &str = "OPRA";

/// Lists and routes US options over one Alpaca connection.
pub struct AlpacaContracts {
    adapter: AlpacaAdapter,
}

impl AlpacaContracts {
    pub fn new(adapter: AlpacaAdapter) -> Self {
        Self { adapter }
    }
}

/// One entry of Alpaca's `option_contracts` as a listed contract on
/// `underlying`. Its `symbol` is the OCC symbol, which also names the option's
/// own root (SPXW on SPX). An entry without a usable symbol, right, strike or
/// expiry is skipped.
pub(crate) fn option_contract(c: &serde_json::Value, underlying: &str) -> Option<ListedContract> {
    let symbol = c["symbol"].as_str()?;
    let Some((root, expiry, right, strike)) = occ::parse(symbol) else {
        tracing::warn!(symbol, "Alpaca option without an OCC symbol; skipped");
        return None;
    };
    // Alpaca states the terms too; they must agree with the symbol.
    let stated_right = match c["type"].as_str() {
        Some("call") => Some(OptionKind::Call),
        Some("put") => Some(OptionKind::Put),
        _ => None,
    };
    let stated_strike: Option<f64> = c["strike_price"].as_str().and_then(|s| s.parse().ok());
    if stated_right != Some(right) || stated_strike != Some(strike) {
        tracing::warn!(symbol, "Alpaca option whose terms disagree with its symbol; skipped");
        return None;
    }
    let own_root: String = underlying.chars().filter(|ch| *ch != '.' && *ch != ' ').collect();
    Some(ListedContract {
        kind: ContractKindTag::Options,
        underlying_symbol: underlying.to_string(),
        option_root: (root != own_root).then_some(root),
        expiry,
        right: Some(right),
        strike: Some(strike),
        multiplier: c["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(100.0),
        exchange_symbol: None,
        // Alpaca routes options by symbol, so it keeps no id of its own.
        provider_id: None,
        provider_symbol: None,
        provider_exchange: None,
        tick_size: None,
        expires_at: None,
    })
}

#[async_trait]
impl ContractSource for AlpacaContracts {
    fn product(&self) -> &'static str {
        CODE
    }

    fn kinds(&self) -> &'static [ContractKindTag] {
        &[ContractKindTag::Options]
    }

    fn lists(&self, market_venue: &str, kind: ContractKindTag) -> bool {
        market_venue == US_OPTIONS && kind == ContractKindTag::Options
    }

    async fn list(&self, market_venue: &str, kind: ContractKindTag, underlying: &InstrumentRef) -> Result<Vec<ListedContract>, String> {
        if market_venue != US_OPTIONS || kind != ContractKindTag::Options {
            let what = match kind {
                ContractKindTag::Options => "options",
                ContractKindTag::Futures => "futures",
            };
            return Err(format!("Alpaca cannot list {what} on {market_venue}: it lists US options ({US_OPTIONS}) only"));
        }
        self.adapter.list_option_contracts(&underlying.symbol).await.map_err(|e| e.to_string())
    }
}

#[async_trait]
impl ContractRouting for AlpacaContracts {
    fn broker_code(&self) -> &'static str {
        CODE
    }

    fn trades(&self, market_venue: &str, kind: ContractKindTag) -> bool {
        market_venue == US_OPTIONS && kind == ContractKindTag::Options
    }

    /// Alpaca's symbol for a US option is the OCC symbol itself.
    async fn route(&self, contract: &ContractRef) -> Result<BrokerRoute, String> {
        if occ::parse(&contract.canonical_symbol).is_none() {
            return Err(format!("{} is not an OCC symbol", contract.canonical_symbol));
        }
        Ok(BrokerRoute { broker_symbol: contract.canonical_symbol.clone(), broker_exchange: None, native_id: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use serde_json::json;

    fn contracts() -> AlpacaContracts {
        AlpacaContracts::new(AlpacaAdapter::new("k".into(), "s".into(), "PAPER"))
    }

    #[test]
    fn lists_us_options_only() {
        let alpaca = contracts();
        assert!(alpaca.lists(US_OPTIONS, ContractKindTag::Options));
        assert!(!alpaca.lists("XCME", ContractKindTag::Options));
        assert!(!alpaca.lists(US_OPTIONS, ContractKindTag::Futures));
    }

    #[test]
    fn an_option_contract_maps_right_strike_expiry_multiplier_and_root() {
        let entry = json!({
            "symbol": "SPXW261218C05000000", "underlying_symbol": "SPX", "type": "call",
            "strike_price": "5000", "expiration_date": "2026-12-18", "size": "100", "tradable": true
        });
        let c = option_contract(&entry, "SPX").unwrap();
        assert_eq!(c.kind, ContractKindTag::Options);
        assert_eq!(c.underlying_symbol, "SPX");
        assert_eq!(c.option_root.as_deref(), Some("SPXW"));
        assert_eq!(c.expiry, NaiveDate::from_ymd_opt(2026, 12, 18).unwrap());
        assert_eq!((c.right, c.strike, c.multiplier), (Some(OptionKind::Call), Some(5000.0), 100.0));
        assert_eq!((c.provider_id, c.exchange_symbol), (None, None));

        let own = json!({"symbol": "AAPL261218P00200000", "type": "put", "strike_price": "200", "size": "100"});
        let c = option_contract(&own, "AAPL").unwrap();
        assert_eq!((c.option_root, c.right), (None, Some(OptionKind::Put)));
    }

    #[test]
    fn an_entry_that_is_not_a_clean_occ_option_is_skipped() {
        assert!(option_contract(&json!({"symbol": "AAPL", "type": "call", "strike_price": "1"}), "AAPL").is_none());
        let disagree = json!({"symbol": "AAPL261218P00200000", "type": "call", "strike_price": "200"});
        assert!(option_contract(&disagree, "AAPL").is_none());
    }

    #[tokio::test]
    async fn routing_uses_the_occ_symbol() {
        let contract = ContractRef {
            market_venue: "OPRA".into(),
            kind: ContractKindTag::Options,
            canonical_symbol: "SPXW261218C05000000".into(),
            underlying_symbol: "SPX".into(),
            expiry: NaiveDate::from_ymd_opt(2026, 12, 18).unwrap(),
            right: Some(OptionKind::Call),
            strike: Some(5000.0),
            multiplier: 100.0,
        };
        let route = contracts().route(&contract).await.unwrap();
        assert_eq!(route, BrokerRoute { broker_symbol: "SPXW261218C05000000".into(), broker_exchange: None, native_id: None });
        assert!(contracts().trades("OPRA", ContractKindTag::Options));
        assert!(!contracts().trades("XCME", ContractKindTag::Futures));
    }

    #[tokio::test]
    async fn only_us_options_are_listed() {
        let es = InstrumentRef { id: 0, symbol: "ES".into(), instrument_class: None, asset_class: None, venue: Some("XCME".into()) };
        assert!(contracts().list("XCME", ContractKindTag::Futures, &es).await.is_err());
    }

    /// The product declares the kinds its source lists.
    #[test]
    fn product_declares_the_kinds_the_source_lists() {
        let product = crate::md::products::products().into_iter().find(|p| p.code == CODE).unwrap();
        assert_eq!(product.contracts, contracts().kinds());
        assert!(product.covers.venue(US_OPTIONS));
    }

    /// A connection's adapter offers the source and routing for registration.
    #[test]
    fn the_adapter_offers_its_contract_capabilities() {
        use crate::adapter::BrokerAdapter;
        let adapter = AlpacaAdapter::new("k".into(), "s".into(), "PAPER");
        assert_eq!(adapter.contract_source().unwrap().product(), CODE);
        assert_eq!(adapter.contract_routing().unwrap().broker_code(), CODE);
    }
}
