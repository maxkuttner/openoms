//! The registry of data products: what each provider relays, for which venues.
//!
//! No database here; the per-venue order and enabled flags live in `venue_source`
//! (see the binary's `venue_sources` module). A product's `code` is the
//! `Quote.source_code` its feed emits, so a quote can be traced to its product.

use crate::connectors::ibkr_tws::exchanges;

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

#[derive(Clone)]
pub struct Product {
    /// Equals the `Quote.source_code` the feed emits.
    pub code: &'static str,
    pub provider: &'static str,
    pub label: &'static str,
    pub covers: fn(&str) -> bool,
    pub quotes: bool,
    pub closes: bool,
    pub kind: ProductKind,
}

/// US equity MICs Alpaca lists (its exchange labels mapped to MICs).
const ALPACA_MICS: &[&str] = &["XNAS", "XNYS", "ARCX", "XASE", "BATS", "IEXG", "OTCM"];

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
    exchanges::knows_mic(v)
}
fn opra(v: &str) -> bool {
    v == "OPRA"
}
fn alpaca_us(v: &str) -> bool {
    ALPACA_MICS.contains(&v)
}

fn own(code: &'static str, provider: &'static str, label: &'static str, covers: fn(&str) -> bool) -> Product {
    Product { code, provider, label, covers, quotes: true, closes: true, kind: ProductKind::OwnFeed }
}

/// Alpaca for a given market-data feed. Only visibility on the board: no Alpaca
/// quote or close source is built. `sip` is the consolidated tape (a relay of the
/// venue's data); anything else (free `iex`) prices IEX only.
pub fn alpaca(feed: &str) -> Product {
    let kind = if feed.eq_ignore_ascii_case("sip") { ProductKind::BrokerRelay } else { ProductKind::DifferentMarket };
    Product { code: "ALPACA", provider: "Alpaca", label: "Alpaca", covers: alpaca_us, quotes: false, closes: false, kind }
}

pub fn products() -> Vec<Product> {
    vec![
        own("BINANCE", "Binance", "Binance", binance),
        own("BYBIT", "Bybit", "Bybit", bybit),
        own("OKX", "OKX", "OKX", okx),
        own("COINBASE", "Coinbase", "Coinbase", coinbase),
        Product { code: "IBKR_TWS", provider: "Interactive Brokers", label: "IBKR (TWS)", covers: ibkr, quotes: true, closes: true, kind: ProductKind::BrokerRelay },
        Product { code: "DATABENTO", provider: "Databento", label: "Databento OPRA", covers: opra, quotes: true, closes: true, kind: ProductKind::Vendor },
        // No Alpaca data-feed setting exists in the credentials; free IEX is the default.
        alpaca("iex"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(code: &str) -> Product {
        products().into_iter().find(|p| p.code == code).unwrap()
    }

    #[test]
    fn binance_feed_covers_only_binance() {
        let p = get("BINANCE");
        assert!((p.covers)("BINANCE"));
        assert!(!(p.covers)("BYBIT") && !(p.covers)("XNYS"));
        assert_eq!(p.kind, ProductKind::OwnFeed);
    }

    #[test]
    fn ibkr_covers_cme_and_xnys_not_binance() {
        let p = get("IBKR_TWS");
        assert!((p.covers)("XCME") && (p.covers)("XNYS"));
        assert!(!(p.covers)("BINANCE"));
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
        assert!((alpaca("sip").covers)("XNAS"));
    }
}
