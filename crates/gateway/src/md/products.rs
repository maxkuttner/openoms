//! The registry of data products: what each provider relays, for which venues.
//!
//! No database here; the per-venue order and enabled flags live in `venue_source`
//! (see the binary's `venue_sources` module). A product's `code` is the
//! `Quote.source_code` its feed emits, so a quote can be traced to its product.

use crate::connectors::ibkr_tws::exchanges;
use crate::md::bars::BarTier;
use crate::md::contracts::ContractKindTag;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProductKind {
    /// A venue's own feed: the primary source for that venue.
    OwnFeed,
    /// A broker relaying the venue's data.
    BrokerRelay,
    /// A data vendor.
    Vendor,
    /// Prices a different market than the venue (e.g. Alpaca's free IEX feed):
    /// shown on the board, never used for a mark or a close.
    DifferentMarket,
}

/// Which venues a product covers.
#[derive(Clone, Copy)]
pub enum Covers {
    By(fn(&str) -> bool),
    Mics(&'static [&'static str]),
}

impl Covers {
    pub fn venue(&self, v: &str) -> bool {
        match self {
            Covers::By(f) => f(v),
            Covers::Mics(m) => m.contains(&v),
        }
    }
}

#[derive(Clone)]
pub struct Product {
    /// Equals the `Quote.source_code` the feed emits.
    pub code: &'static str,
    pub provider: &'static str,
    pub label: &'static str,
    pub covers: Covers,
    pub quotes: bool,
    pub closes: bool,
    pub kind: ProductKind,
    /// Stored bar tiers this product can serve history for (empty = no history).
    pub bars: &'static [BarTier],
    /// Whether it streams individual trades (the tape).
    pub trades: bool,
    /// Order book levels per side it offers: 1 = top of book, 0 = none.
    pub depth: u8,
    /// Contract lists it can serve (options chains, futures expiries); empty = none.
    pub contracts: &'static [ContractKindTag],
}

const ALL_TIERS: &[BarTier] = &[BarTier::M1, BarTier::H1, BarTier::D1];

/// US equity MICs Alpaca lists (its exchange labels mapped to MICs).
pub(crate) const ALPACA_MICS: &[&str] = &["XNAS", "XNYS", "ARCX", "XASE", "BATS", "IEXG", "OTCM"];

fn binance(v: &str) -> bool {
    v == "BINANCE"
}
fn bybit(v: &str) -> bool {
    v == "BYBIT"
}
fn okx(v: &str) -> bool {
    v == "OKX"
}
fn coinbase(v: &str) -> bool {
    v == "COINBASE"
}
fn ibkr(v: &str) -> bool {
    exchanges::relays(v)
}
fn opra(v: &str) -> bool {
    v == "OPRA"
}
/// Alpaca's US equities, and the US options market it lists contracts on.
fn alpaca_us(v: &str) -> bool {
    ALPACA_MICS.contains(&v) || v == exchanges::US_OPTIONS
}

fn own(code: &'static str, provider: &'static str, label: &'static str, covers: fn(&str) -> bool) -> Product {
    Product { code, provider, label, covers: Covers::By(covers), quotes: true, closes: true, kind: ProductKind::OwnFeed, bars: &[], trades: false, depth: 1, contracts: &[] }
}

/// Alpaca for a given market-data feed. Only visibility on the board: no Alpaca
/// quote or close source is built. `sip` is the consolidated tape (a relay of the
/// venue's data); anything else (free `iex`) prices IEX only.
pub fn alpaca(feed: &str) -> Product {
    let kind = if feed.eq_ignore_ascii_case("sip") { ProductKind::BrokerRelay } else { ProductKind::DifferentMarket };
    Product { code: "ALPACA", provider: "Alpaca", label: "Alpaca", covers: Covers::By(alpaca_us), quotes: false, closes: false, kind, bars: &[], trades: false, depth: 0, contracts: &[ContractKindTag::Options] }
}

pub fn products() -> Vec<Product> {
    vec![
        Product { bars: ALL_TIERS, trades: true, depth: 20, ..own("BINANCE", "Binance", "Binance", binance) },
        own("BYBIT", "Bybit", "Bybit", bybit),
        own("OKX", "OKX", "OKX", okx),
        own("COINBASE", "Coinbase", "Coinbase", coinbase),
        Product { code: "IBKR_TWS", provider: "Interactive Brokers", label: "IBKR (TWS)", covers: Covers::By(ibkr), quotes: true, closes: true, kind: ProductKind::BrokerRelay, bars: ALL_TIERS, trades: true, depth: 1, contracts: &[ContractKindTag::Options, ContractKindTag::Futures] },
        // Databento OPRA keeps its original code: venue_source rows and the
        // OPRA feed's `source_code` already use it.
        Product { code: "DATABENTO", provider: "Databento", label: "Databento OPRA.PILLAR", covers: Covers::By(opra), quotes: true, closes: true, kind: ProductKind::Vendor, bars: ALL_TIERS, trades: true, depth: 1, contracts: &[] },
        // No Alpaca data-feed setting exists in the credentials; free IEX is the default.
        alpaca("iex"),
    ]
    .into_iter()
    .chain(DATABENTO_DATASETS.iter().map(databento))
    .collect()
}

/// A Databento dataset other than OPRA: listed on the board for the venues it
/// covers, no feed or close source built for it yet.
pub struct Dataset {
    /// Product code, `DATABENTO_` + the dataset with `.` as `_`.
    pub code: &'static str,
    /// Databento's dataset id, e.g. `GLBX.MDP3`.
    pub dataset: &'static str,
    /// Board label: "Databento " + the dataset id.
    pub label: &'static str,
    /// The venue rows (MICs) it covers.
    pub mics: &'static [&'static str],
    /// A single exchange's own book for US equities: not the consolidated
    /// market a US listing is priced from (see the spec's US rule).
    pub single_us_exchange: bool,
}

macro_rules! ds {
    ($code:literal, $dataset:literal, $mics:expr) => {
        Dataset { code: $code, dataset: $dataset, label: concat!("Databento ", $dataset), mics: $mics, single_us_exchange: false }
    };
}
macro_rules! us1 {
    ($code:literal, $dataset:literal, $mics:expr) => {
        Dataset { code: $code, dataset: $dataset, label: concat!("Databento ", $dataset), mics: $mics, single_us_exchange: true }
    };
}

/// US equity listing venues the consolidated EQUS datasets cover.
const US_EQUITY_MICS: &[&str] = &["XNAS", "XNYS", "ARCX", "XASE", "BATS", "IEXG"];

/// Databento's venue datasets (docs: databento.com/docs/venues-and-datasets),
/// OPRA aside. Reference data (security master, corporate actions) and the
/// DBIX indices have no venue row and are left out.
pub const DATABENTO_DATASETS: &[Dataset] = &[
    // futures and options venues: the venue's own data
    ds!("DATABENTO_GLBX_MDP3", "GLBX.MDP3", &["XCME", "XCBT", "XNYM", "XCEC"]),
    ds!("DATABENTO_XEUR_EOBI", "XEUR.EOBI", &["XEUR"]),
    ds!("DATABENTO_XEEE_EOBI", "XEEE.EOBI", &["XEEE"]),
    ds!("DATABENTO_IFEU_IMPACT", "IFEU.IMPACT", &["IFEU"]),
    ds!("DATABENTO_IFLL_IMPACT", "IFLL.IMPACT", &["IFLL"]),
    ds!("DATABENTO_IFUS_IMPACT", "IFUS.IMPACT", &["IFUS"]),
    ds!("DATABENTO_NDEX_IMPACT", "NDEX.IMPACT", &["NDEX"]),
    ds!("DATABENTO_XCBF_PITCH", "XCBF.PITCH", &["XCBF"]),
    // US equities, consolidated across exchanges
    ds!("DATABENTO_EQUS_MINI", "EQUS.MINI", US_EQUITY_MICS),
    ds!("DATABENTO_EQUS_SUMMARY", "EQUS.SUMMARY", US_EQUITY_MICS),
    // US equities, one exchange's book each
    us1!("DATABENTO_XNAS_ITCH", "XNAS.ITCH", &["XNAS"]),
    us1!("DATABENTO_XNAS_BASIC", "XNAS.BASIC", &["XNAS"]),
    us1!("DATABENTO_XPSX_ITCH", "XPSX.ITCH", &["XPSX"]),
    us1!("DATABENTO_XBOS_ITCH", "XBOS.ITCH", &["XBOS"]),
    us1!("DATABENTO_XNYS_PILLAR", "XNYS.PILLAR", &["XNYS"]),
    us1!("DATABENTO_ARCX_PILLAR", "ARCX.PILLAR", &["ARCX"]),
    us1!("DATABENTO_XASE_PILLAR", "XASE.PILLAR", &["XASE"]),
    us1!("DATABENTO_XCHI_PILLAR", "XCHI.PILLAR", &["XCHI"]),
    us1!("DATABENTO_XCIS_TRADESBBO", "XCIS.TRADESBBO", &["XCIS"]),
    us1!("DATABENTO_BATS_PITCH", "BATS.PITCH", &["BATS"]),
    us1!("DATABENTO_BATY_PITCH", "BATY.PITCH", &["BATY"]),
    us1!("DATABENTO_EDGA_PITCH", "EDGA.PITCH", &["EDGA"]),
    us1!("DATABENTO_EDGX_PITCH", "EDGX.PITCH", &["EDGX"]),
    us1!("DATABENTO_IEXG_TOPS", "IEXG.TOPS", &["IEXG"]),
    us1!("DATABENTO_MEMX_MEMOIR", "MEMX.MEMOIR", &["MEMX"]),
    us1!("DATABENTO_EPRL_DOM", "EPRL.DOM", &["EPRL"]),
    us1!("DATABENTO_OCEA_MEMOIR", "OCEA.MEMOIR", &["OCEA"]),
];

/// The product of a Databento dataset: listed only, no feed built yet.
fn databento(d: &'static Dataset) -> Product {
    let kind = if d.single_us_exchange { ProductKind::DifferentMarket } else { ProductKind::Vendor };
    Product { code: d.code, provider: "Databento", label: d.label, covers: Covers::Mics(d.mics), quotes: false, closes: false, kind, bars: &[], trades: false, depth: 0, contracts: &[] }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn get(code: &str) -> Product {
        products().into_iter().find(|p| p.code == code).unwrap()
    }

    /// Only the connectors with a contract source declare contracts.
    #[test]
    fn contract_lists_come_from_ibkr_and_alpaca() {
        let listing: Vec<_> = products().into_iter().filter(|p| !p.contracts.is_empty()).map(|p| p.code).collect();
        assert_eq!(listing, ["IBKR_TWS", "ALPACA"]);
        // Alpaca lists OPRA's contracts but relays no OPRA quotes.
        assert!(get("ALPACA").covers.venue("OPRA") && !get("ALPACA").quotes);
    }

    #[test]
    fn binance_feed_covers_only_binance() {
        let p = get("BINANCE");
        assert!(p.covers.venue("BINANCE"));
        assert!(!p.covers.venue("BYBIT") && !p.covers.venue("XNYS"));
        assert_eq!(p.kind, ProductKind::OwnFeed);
    }

    #[test]
    fn ibkr_covers_cme_and_xnys_not_binance() {
        let p = get("IBKR_TWS");
        assert!(p.covers.venue("XCME") && p.covers.venue("XNYS"));
        assert!(!p.covers.venue("BINANCE"));
        assert_eq!(p.kind, ProductKind::BrokerRelay);
    }

    /// Every product with a close source built for it says so; Alpaca has none.
    #[test]
    fn products_with_close_sources_offer_closes() {
        for code in ["BINANCE", "BYBIT", "OKX", "COINBASE", "IBKR_TWS", "DATABENTO"] {
            assert!(get(code).closes, "{code}");
        }
        assert!(get("IBKR_TWS").quotes, "IBKR TWS streams quotes");
        assert!(!get("ALPACA").closes);
    }

    #[test]
    fn alpaca_iex_is_a_different_market() {
        assert_eq!(get("ALPACA").kind, ProductKind::DifferentMarket);
        assert_eq!(alpaca("iex").kind, ProductKind::DifferentMarket);
        assert_eq!(alpaca("sip").kind, ProductKind::BrokerRelay);
        assert!(alpaca("sip").covers.venue("XNAS"));
    }

    #[test]
    fn databento_datasets_sit_on_their_venue_rows() {
        let glbx = get("DATABENTO_GLBX_MDP3");
        assert!(["XCME", "XCBT", "XNYM", "XCEC"].iter().all(|m| glbx.covers.venue(m)));
        assert!(!glbx.covers.venue("XEUR"));
        assert_eq!((glbx.kind, glbx.label, glbx.quotes, glbx.closes), (ProductKind::Vendor, "Databento GLBX.MDP3", false, false));
        assert!(get("DATABENTO_XEUR_EOBI").covers.venue("XEUR"));
        // consolidated US equities price a US listing; one exchange's book does not
        assert_eq!(get("DATABENTO_EQUS_MINI").kind, ProductKind::Vendor);
        assert!(get("DATABENTO_EQUS_MINI").covers.venue("XNAS"));
        assert_eq!(get("DATABENTO_XNAS_ITCH").kind, ProductKind::DifferentMarket);
        assert!(!get("DATABENTO_XNAS_ITCH").covers.venue("XNYS"));
    }

    #[test]
    fn products_declare_capabilities() {
        let b = get("BINANCE");
        assert!(b.bars.contains(&BarTier::H1) && b.trades);
        assert_eq!(b.depth, 20);
        assert_eq!(get("ALPACA").depth, 0);
        assert!(get("ALPACA").bars.is_empty() && !get("ALPACA").trades);
        assert_eq!((get("BYBIT").depth, get("BYBIT").bars.len(), get("BYBIT").trades), (1, 0, false));
        assert_eq!((get("IBKR_TWS").depth, get("IBKR_TWS").bars.len()), (1, 3));
        assert_eq!((get("DATABENTO").depth, get("DATABENTO").bars.len()), (1, 3));
        assert_eq!(get("DATABENTO_GLBX_MDP3").depth, 0);
    }

    #[test]
    fn product_codes_are_unique() {
        let all = products();
        let mut codes: Vec<_> = all.iter().map(|p| p.code).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
    }
}
