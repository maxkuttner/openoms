//! IBKR as a contract source and as contract routing.
//!
//! Listing: US options on the consolidated US options market (OPRA) and
//! futures on the exchanges IBKR maps (CME), both by one contract-details
//! request per underlying or root. Requests go through the client, which paces
//! every message under the shared gateway budget (`client::MESSAGES_PER_SECOND`).
//!
//! Routing: from a contract's canonical symbol (OCC for US options, the
//! exchange's own symbol for futures) to IBKR's contract and conId, looked up
//! when the first order for it arrives.

use std::sync::Arc;

use async_trait::async_trait;
use dataprovider::{InstrumentRef, OptionKind};

use super::client::{ContractQuery, OptionTerms, SecType, TwsClient, TwsContract};
use super::exchanges::{from_mic, US_OPTIONS};
use super::feed::{any_live_client, ClientFn, SOURCE_CODE};
use crate::md::contracts::{ContractKindTag, ContractSource, ListedContract};
use crate::md::occ;
use crate::routing::{BrokerRoute, ContractRef, ContractRouting};

/// IBKR routes US options through its smart router.
const SMART: &str = "SMART";

/// Lists and routes contracts over whichever IBKR session is up.
pub struct IbkrContracts {
    client: ClientFn,
}

impl IbkrContracts {
    pub fn new(client: ClientFn) -> Self {
        Self { client }
    }

    /// On any connected IBKR session (LIVE's, else PAPER's).
    pub fn process_wide() -> Self {
        Self::new(Arc::new(any_live_client))
    }

    fn client(&self) -> Result<Arc<dyn TwsClient>, String> {
        (self.client)().ok_or_else(|| "IBKR is not connected".to_string())
    }

    /// Every listed option on `underlying`, one request for the whole chain.
    async fn options(&self, market_venue: &str, underlying: &InstrumentRef) -> Result<Vec<ListedContract>, String> {
        if market_venue != US_OPTIONS {
            return Err(format!("IBKR (TWS) cannot list options on {market_venue}: it lists US options ({US_OPTIONS}) only"));
        }
        let query = ContractQuery {
            symbol: Some(ibkr_symbol(&underlying.symbol)),
            currency: Some("USD".into()),
            sec_type: Some(SecType::Opt),
            ..ContractQuery::default()
        };
        let listed = self.client()?.contract_details(&query).await.map_err(|e| e.to_string())?;
        Ok(listed.iter().filter_map(|c| listed_option(c, &underlying.symbol)).collect())
    }

    /// Every live contract of the futures root `root.symbol` on `market_venue`.
    async fn futures(&self, market_venue: &str, root: &InstrumentRef) -> Result<Vec<ListedContract>, String> {
        let exchange = from_mic(market_venue)
            .ok_or_else(|| format!("IBKR (TWS) cannot list futures on {market_venue}: it has no exchange for it"))?;
        let query = ContractQuery {
            symbol: Some(root.symbol.clone()),
            exchange: Some(exchange.to_string()),
            sec_type: Some(SecType::Fut),
            ..ContractQuery::default()
        };
        let listed = self.client()?.contract_details(&query).await.map_err(|e| e.to_string())?;
        // The futures IBKR lists trade on US exchanges whose trading day is
        // Chicago's (CME); a contract whose last day has passed there is gone.
        let today = chrono::Utc::now().with_timezone(&chrono_tz::America::Chicago).date_naive();
        let mut seen = std::collections::HashSet::new();
        Ok(listed
            .iter()
            // IBKR may answer a contract twice; an expired one is not offered.
            .filter(|c| seen.insert(c.con_id) && c.last_trade.is_none_or(|d| d >= today))
            .filter_map(|c| listed_future(c, &root.symbol))
            .collect())
    }

    /// IBKR's option contract for an OCC symbol.
    async fn route_option(&self, contract: &ContractRef) -> Result<BrokerRoute, String> {
        let (root, expiry, right, strike) =
            occ::parse(&contract.canonical_symbol).ok_or_else(|| format!("{} is not an OCC symbol", contract.canonical_symbol))?;
        let query = ContractQuery {
            symbol: Some(ibkr_symbol(&contract.underlying_symbol)),
            currency: Some("USD".into()),
            sec_type: Some(SecType::Opt),
            option: Some(OptionTerms {
                expiry,
                right: match right {
                    OptionKind::Call => "C",
                    OptionKind::Put => "P",
                },
                strike_thousandths: (strike * 1000.0).round() as u64,
                trading_class: root,
            }),
            ..ContractQuery::default()
        };
        let found = self.only_one(&contract.canonical_symbol, &query).await?;
        Ok(BrokerRoute { broker_symbol: found.local_symbol, broker_exchange: Some(SMART.into()), native_id: Some(found.con_id.to_string()) })
    }

    /// IBKR's futures contract for the exchange's own symbol (`ESZ6`).
    async fn route_future(&self, contract: &ContractRef) -> Result<BrokerRoute, String> {
        let exchange = from_mic(&contract.market_venue).ok_or_else(|| format!("IBKR has no exchange for {}", contract.market_venue))?;
        let query = ContractQuery {
            local_symbol: Some(contract.canonical_symbol.clone()),
            exchange: Some(exchange.to_string()),
            sec_type: Some(SecType::Fut),
            ..ContractQuery::default()
        };
        let found = self.only_one(&contract.canonical_symbol, &query).await?;
        Ok(BrokerRoute { broker_symbol: found.local_symbol, broker_exchange: Some(found.exchange), native_id: Some(found.con_id.to_string()) })
    }

    /// The one contract `query` names; none or several is an error.
    async fn only_one(&self, what: &str, query: &ContractQuery) -> Result<TwsContract, String> {
        let mut found = self.client()?.contract_details(query).await.map_err(|e| e.to_string())?;
        // IBKR may answer a contract more than once, in any order.
        let mut seen = std::collections::HashSet::new();
        found.retain(|c| seen.insert(c.con_id));
        match found.len() {
            0 => Err(format!("IBKR has no contract for {what}")),
            1 => Ok(found.remove(0)),
            n => Err(format!("IBKR has {n} contracts for {what}")),
        }
    }
}

/// How IBKR spells a share class: `BRK B`, where others write `BRK.B`.
fn ibkr_symbol(symbol: &str) -> String {
    symbol.replace('.', " ")
}

/// An IBKR option as a listed contract (public so the binary can check that
/// listing and importing map a contract the same way). Its local symbol is the OCC symbol
/// padded to a 6-character root (`SPXW  261218C05000000`), and that root is
/// its trading class. A contract without one is not a US-listed option.
pub fn listed_option(c: &TwsContract, underlying: &str) -> Option<ListedContract> {
    let Some((root, expiry, right, strike)) = occ::parse(&c.local_symbol.replace(' ', "")) else {
        tracing::warn!(con_id = c.con_id, local_symbol = %c.local_symbol, "IBKR option without an OCC symbol; skipped");
        return None;
    };
    // Only a root other than the underlying's own (SPXW on SPX) is named.
    let own_root: String = underlying.chars().filter(|ch| *ch != '.' && *ch != ' ').collect();
    Some(ListedContract {
        kind: ContractKindTag::Options,
        underlying_symbol: underlying.to_string(),
        option_root: (root != own_root).then_some(root),
        expiry,
        right: Some(right),
        strike: Some(strike),
        multiplier: c.multiplier,
        exchange_symbol: None,
        // The same mapping an import writes (see `resolve::to_broker_instrument`).
        provider_id: Some(c.con_id.to_string()),
        provider_symbol: Some(c.local_symbol.clone()),
        provider_exchange: Some(SMART.into()),
        tick_size: None,
        expires_at: c.last_trade_at,
    })
}

/// An IBKR future as a listed contract of root `root`. Its local symbol
/// (`ESZ6`) is the exchange's own symbol; a contract without one is still
/// returned, so the caller can report it. One without a last trade day has
/// no expiry and is skipped.
fn listed_future(c: &TwsContract, root: &str) -> Option<ListedContract> {
    let Some(expiry) = c.last_trade else {
        tracing::warn!(con_id = c.con_id, local_symbol = %c.local_symbol, "IBKR future without a last trade day; skipped");
        return None;
    };
    Some(ListedContract {
        kind: ContractKindTag::Futures,
        underlying_symbol: root.to_string(),
        option_root: None,
        expiry,
        right: None,
        strike: None,
        multiplier: c.multiplier,
        exchange_symbol: Some(c.local_symbol.clone()).filter(|s| !s.is_empty()),
        provider_id: Some(c.con_id.to_string()),
        provider_symbol: None,
        provider_exchange: Some(c.exchange.clone()),
        tick_size: Some(c.min_tick).filter(|t| *t > 0.0),
        expires_at: c.last_trade_at,
    })
}

#[async_trait]
impl ContractSource for IbkrContracts {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    fn kinds(&self) -> &'static [ContractKindTag] {
        &[ContractKindTag::Options, ContractKindTag::Futures]
    }

    /// US options on OPRA; futures on the exchanges IBKR has a code for.
    fn lists(&self, market_venue: &str, kind: ContractKindTag) -> bool {
        match kind {
            ContractKindTag::Options => market_venue == US_OPTIONS,
            ContractKindTag::Futures => from_mic(market_venue).is_some(),
        }
    }

    async fn list(&self, market_venue: &str, kind: ContractKindTag, underlying: &InstrumentRef) -> Result<Vec<ListedContract>, String> {
        match kind {
            ContractKindTag::Options => self.options(market_venue, underlying).await,
            ContractKindTag::Futures => self.futures(market_venue, underlying).await,
        }
    }
}

#[async_trait]
impl ContractRouting for IbkrContracts {
    fn broker_code(&self) -> &'static str {
        SOURCE_CODE
    }

    fn trades(&self, market_venue: &str, kind: ContractKindTag) -> bool {
        match kind {
            ContractKindTag::Options => market_venue == US_OPTIONS,
            ContractKindTag::Futures => from_mic(market_venue).is_some(),
        }
    }

    async fn route(&self, contract: &ContractRef) -> Result<BrokerRoute, String> {
        match contract.kind {
            ContractKindTag::Options => self.route_option(contract).await,
            ContractKindTag::Futures => self.route_future(contract).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::ibkr_tws::client::FakeTws;
    use chrono::NaiveDate;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn option(con_id: i64, symbol: &str, local: &str, right: &str, strike: f64) -> TwsContract {
        TwsContract {
            con_id,
            symbol: symbol.into(),
            exchange: "SMART".into(),
            primary_exchange: "CBOE".into(),
            currency: "USD".into(),
            min_tick: 0.05,
            lot_size: None,
            name: symbol.into(),
            isin: None,
            sec_type: SecType::Opt,
            local_symbol: local.into(),
            multiplier: 100.0,
            last_trade: Some(day(2026, 12, 18)),
            last_trade_at: None,
            strike: Some(strike),
            right: Some(right.into()),
        }
    }

    fn future(con_id: i64, local: &str, last: NaiveDate) -> TwsContract {
        TwsContract {
            con_id,
            symbol: "ES".into(),
            exchange: "CME".into(),
            primary_exchange: String::new(),
            currency: "USD".into(),
            min_tick: 0.25,
            lot_size: None,
            name: "E-mini S&P 500".into(),
            isin: None,
            sec_type: SecType::Fut,
            local_symbol: local.into(),
            multiplier: 50.0,
            last_trade: Some(last),
            last_trade_at: Some(last.and_hms_opt(14, 30, 0).unwrap().and_utc()),
            strike: None,
            right: None,
        }
    }

    fn source(fake: FakeTws) -> IbkrContracts {
        let client: Arc<dyn TwsClient> = Arc::new(fake);
        IbkrContracts::new(Arc::new(move || Some(client.clone())))
    }

    fn instrument(symbol: &str) -> InstrumentRef {
        InstrumentRef { id: 1, symbol: symbol.into(), instrument_class: Some("SPOT".into()), asset_class: Some("INDEX".into()), venue: Some("XNYS".into()) }
    }

    #[test]
    fn lists_us_options_and_futures_on_mapped_exchanges_only() {
        let ibkr = IbkrContracts::new(Arc::new(|| None));
        assert!(ibkr.lists(US_OPTIONS, ContractKindTag::Options));
        assert!(ibkr.lists("XCME", ContractKindTag::Futures));
        // Options on futures (the CME options market) are not listed by IBKR here.
        assert!(!ibkr.lists("XCME", ContractKindTag::Options));
        // No futures on the options market, nor on an exchange IBKR has no code for.
        assert!(!ibkr.lists(US_OPTIONS, ContractKindTag::Futures));
        assert!(!ibkr.lists("XNOWHERE", ContractKindTag::Futures));
    }

    #[tokio::test]
    async fn options_listing_maps_right_strike_expiry_multiplier_and_root() {
        let fake = FakeTws::new();
        fake.add_contract(option(11, "SPX", "SPX   261218P04000000", "P", 4000.0));
        fake.add_contract(option(12, "SPX", "SPXW  261218C05000000", "C", 5000.0));
        fake.add_contract(option(13, "AAPL", "AAPL  261218C00200000", "C", 200.0));
        let listed = source(fake).list("OPRA", ContractKindTag::Options, &instrument("SPX")).await.unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");

        let standard = &listed[0];
        assert_eq!(standard.kind, ContractKindTag::Options);
        assert_eq!(standard.underlying_symbol, "SPX");
        assert_eq!(standard.option_root, None, "the underlying's own root");
        assert_eq!((standard.expiry, standard.right, standard.strike), (day(2026, 12, 18), Some(OptionKind::Put), Some(4000.0)));
        assert_eq!(standard.multiplier, 100.0);
        assert_eq!((standard.provider_id.as_deref(), standard.exchange_symbol.as_deref()), (Some("11"), None));
        assert_eq!(
            (standard.provider_symbol.as_deref(), standard.provider_exchange.as_deref()),
            (Some("SPX   261218P04000000"), Some("SMART")),
            "mapped as an import maps it"
        );

        let weekly = &listed[1];
        assert_eq!(weekly.option_root.as_deref(), Some("SPXW"), "the trading class keeps weeklies apart");
        assert_eq!((weekly.right, weekly.strike), (Some(OptionKind::Call), Some(5000.0)));
    }

    #[tokio::test]
    async fn a_share_class_is_asked_the_way_ibkr_spells_it() {
        let fake = FakeTws::new();
        let mut brk = option(21, "BRK B", "BRKB  261218C00500000", "C", 500.0);
        brk.primary_exchange = "NYSE".into();
        fake.add_contract(brk);
        let listed = source(fake).list("OPRA", ContractKindTag::Options, &instrument("BRK.B")).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].underlying_symbol, "BRK.B");
        assert_eq!(listed[0].option_root, None, "BRKB is BRK.B's own OCC root");
    }

    #[tokio::test]
    async fn options_are_listed_only_on_the_us_options_market() {
        let err = source(FakeTws::new()).list("XCME", ContractKindTag::Options, &instrument("ES")).await.unwrap_err();
        assert_eq!(err, "IBKR (TWS) cannot list options on XCME: it lists US options (OPRA) only");
    }

    #[tokio::test]
    async fn futures_listing_keeps_live_contracts_once_with_their_terms() {
        let fake = FakeTws::new();
        let esz6 = future(31, "ESZ6", day(2036, 12, 18));
        let at = esz6.last_trade_at;
        fake.add_contract(esz6.clone());
        fake.add_contract(esz6); // answered twice
        fake.add_contract(future(32, "ESH7", day(2037, 3, 19)));
        fake.add_contract(future(33, "ESH0", day(2020, 3, 20))); // expired
        let root = InstrumentRef { id: 0, symbol: "ES".into(), instrument_class: None, asset_class: Some("INDEX".into()), venue: Some("XCME".into()) };
        let listed = source(fake).list("XCME", ContractKindTag::Futures, &root).await.unwrap();
        let symbols: Vec<_> = listed.iter().map(|c| c.exchange_symbol.clone().unwrap()).collect();
        assert_eq!(symbols, ["ESZ6", "ESH7"]);
        let z6 = &listed[0];
        assert_eq!((z6.kind, z6.underlying_symbol.as_str(), z6.expiry, z6.multiplier), (ContractKindTag::Futures, "ES", day(2036, 12, 18), 50.0));
        assert_eq!((z6.right, z6.strike, z6.option_root.as_deref()), (None, None, None));
        assert_eq!((z6.provider_id.as_deref(), z6.provider_exchange.as_deref()), (Some("31"), Some("CME")));
        assert_eq!((z6.tick_size, z6.expires_at), (Some(0.25), at));
    }

    #[tokio::test]
    async fn not_connected_is_an_error_not_an_empty_list() {
        let none = IbkrContracts::new(Arc::new(|| None));
        assert!(none.list("OPRA", ContractKindTag::Options, &instrument("SPX")).await.is_err());
    }

    fn contract_ref(venue: &str, kind: ContractKindTag, canonical: &str, underlying: &str) -> ContractRef {
        let (right, strike) = match kind {
            ContractKindTag::Options => (Some(OptionKind::Call), Some(5000.0)),
            ContractKindTag::Futures => (None, None),
        };
        ContractRef {
            market_venue: venue.into(),
            kind,
            canonical_symbol: canonical.into(),
            underlying_symbol: underlying.into(),
            expiry: day(2026, 12, 18),
            right,
            strike,
            multiplier: 100.0,
        }
    }

    #[tokio::test]
    async fn routing_builds_the_ibkr_option_from_the_occ_symbol() {
        let fake = FakeTws::new();
        // Answered only for exactly this query: SPX, USD, OPT via SMART, with
        // the weekly's trading class, right, strike and expiry.
        let wanted = ContractQuery {
            symbol: Some("SPX".into()),
            currency: Some("USD".into()),
            sec_type: Some(SecType::Opt),
            option: Some(OptionTerms { expiry: day(2026, 12, 18), right: "C", strike_thousandths: 5_000_000, trading_class: "SPXW".into() }),
            ..ContractQuery::default()
        };
        fake.details.lock().unwrap().insert(wanted, vec![option(701, "SPX", "SPXW  261218C05000000", "C", 5000.0)]);
        let route = source(fake).route(&contract_ref("OPRA", ContractKindTag::Options, "SPXW261218C05000000", "SPX")).await.unwrap();
        assert_eq!(
            route,
            BrokerRoute { broker_symbol: "SPXW  261218C05000000".into(), broker_exchange: Some("SMART".into()), native_id: Some("701".into()) }
        );
    }

    #[tokio::test]
    async fn routing_a_future_looks_up_its_exchange_symbol() {
        let fake = FakeTws::new();
        fake.add_contract(future(31, "ESZ6", day(2026, 12, 18)));
        let route = source(fake).route(&contract_ref("XCME", ContractKindTag::Futures, "ESZ6", "ES")).await.unwrap();
        assert_eq!(route, BrokerRoute { broker_symbol: "ESZ6".into(), broker_exchange: Some("CME".into()), native_id: Some("31".into()) });
    }

    #[tokio::test]
    async fn routing_sees_one_contract_however_often_ibkr_answers_it() {
        let fake = FakeTws::new();
        let z6 = future(31, "ESZ6", day(2026, 12, 18));
        // Not adjacent: a duplicate after another answer.
        let wanted = ContractQuery { local_symbol: Some("ESZ6".into()), exchange: Some("CME".into()), sec_type: Some(SecType::Fut), ..ContractQuery::default() };
        fake.details.lock().unwrap().insert(wanted, vec![z6.clone(), future(32, "ESZ6", day(2026, 12, 18)), z6]);
        let err = source(fake).route(&contract_ref("XCME", ContractKindTag::Futures, "ESZ6", "ES")).await.unwrap_err();
        assert_eq!(err, "IBKR has 2 contracts for ESZ6");
    }

    #[tokio::test]
    async fn routing_an_unknown_contract_says_so() {
        let err = source(FakeTws::new()).route(&contract_ref("OPRA", ContractKindTag::Options, "SPX261218C05000000", "SPX")).await.unwrap_err();
        assert!(err.contains("no contract"), "{err}");
    }

    #[test]
    fn trades_us_options_and_exchange_futures() {
        let s = IbkrContracts::new(Arc::new(|| None));
        assert!(s.trades("OPRA", ContractKindTag::Options));
        assert!(s.trades("XCME", ContractKindTag::Futures));
        assert!(!s.trades("XCME", ContractKindTag::Options), "options on futures are not routed yet");
        assert!(!s.trades("MOON", ContractKindTag::Futures));
    }

    /// The product declares the kinds its source lists, so the Data feeds
    /// order and the registered source agree.
    #[test]
    fn product_declares_the_kinds_the_source_lists() {
        let product = crate::md::products::products().into_iter().find(|p| p.code == SOURCE_CODE).unwrap();
        assert_eq!(product.contracts, IbkrContracts::new(Arc::new(|| None)).kinds());
        assert!(product.covers.venue(US_OPTIONS), "it relays the US options market");
    }
}
