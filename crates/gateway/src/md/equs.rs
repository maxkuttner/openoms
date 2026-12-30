//! Databento US equities: live top of book from EQUS.MINI, official closes from EQUS.SUMMARY,
//! and bar history from EQUS.MINI.
//!
//! EQUS.MINI is consolidated across the US exchanges and ATSs, so it prices a US listing
//! the way the NBBO does. EQUS.SUMMARY's daily bar is the official consolidated close
//! (Nasdaq NLS+ end of day). Both are served under one product, `DATABENTO_EQUS_MINI`,
//! because the venue sources board ranks products, not datasets.
//!
//! A price-only vendor on the Databento credential that the OPRA feed already uses.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use databento::{
    dbn::{self, Schema, SType, UNDEF_PRICE},
    live::Subscription,
    LiveClient,
};
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, InstrumentRef, LiveQuoteFeed, LiveSink, Priority, ProviderError, Quote,
    SymbolChanges,
};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::md::bars::{Bar, BarSource, BarTier, FetchError};
use crate::md::dbhist;
use crate::md::products::US_EQUITY_MICS;

/// Its supervisor's name in the stream registry and logs.
pub const LABEL: &str = "DATABENTO/EQUS";

/// The `StreamRegistry` key that a reload aborts and replaces the running session under.
pub const STREAM_CODE: &str = "databento-equs";

/// The product code: the `Quote.source_code`, the close and bar source's product, and the stream-health code.
pub const SOURCE_CODE: &str = "DATABENTO_EQUS_MINI";

/// The stream-health scope that goes with [`SOURCE_CODE`].
pub const HEALTH_SCOPE: &str = "EQUS";

const LIVE_DATASET: &str = "EQUS.MINI";
const CLOSE_DATASET: &str = "EQUS.SUMMARY";

/// What a US equity feed calls a master listing: the symbol with a share-class space
/// written as a dot (IBKR stores `BRK B`, Alpaca and Databento say `BRK.B`).
/// Only a stock or ETF on one of `mics` qualifies.
pub(crate) fn us_equity_symbol(i: &InstrumentRef, mics: &[&str]) -> Option<String> {
    let venue = i.venue.as_deref()?;
    if !mics.contains(&venue) || i.instrument_class.as_deref() != Some("SPOT") || i.asset_class.as_deref() != Some("EQUITY") {
        return None;
    }
    to_us_symbol(&i.symbol)
}

/// The symbol in the dotted share-class form, or `None` when it is not a plain US ticker.
pub(crate) fn to_us_symbol(symbol: &str) -> Option<String> {
    let s = symbol.trim().replace(' ', ".");
    let plain = !s.is_empty() && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.');
    plain.then_some(s)
}

/// The US stock and ETF filter both US equity feeds use. The venue is checked by the feed itself.
pub(crate) fn us_equity_candidates() -> InstrumentFilter {
    InstrumentFilter { instrument_class: Some("SPOT"), asset_class: Some("EQUITY"), venue: None }
}

/// Live EQUS.MINI top of book.
pub struct DatabentoEquityFeed {
    api_key: String,
}

impl DatabentoEquityFeed {
    /// `const fn`, so that `feeds::all` can hold one with a placeholder key as a `'static` value.
    pub const fn new(api_key: String) -> Self {
        Self { api_key }
    }
}

impl DataProvider for DatabentoEquityFeed {
    fn code(&self) -> &'static str {
        SOURCE_CODE
    }
}

impl FeedSymbology for DatabentoEquityFeed {
    fn candidates(&self) -> InstrumentFilter {
        us_equity_candidates()
    }

    fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
        to_us_symbol(symbol)
    }

    fn feed_symbol_of(&self, i: &InstrumentRef) -> Option<String> {
        us_equity_symbol(i, US_EQUITY_MICS)
    }
}

#[async_trait::async_trait]
impl LiveQuoteFeed for DatabentoEquityFeed {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        _events: &LiveSink,
    ) -> Result<(), ProviderError> {
        let mut sym_to_id = dataprovider::symbol_ids(symbols);

        let mut client = LiveClient::builder()
            .key(self.api_key.clone())
            .map_err(|e| ProviderError::Config(e.to_string()))?
            .dataset(LIVE_DATASET)
            .build()
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;

        subscribe(&mut client, sym_to_id.keys().cloned().collect()).await?;
        client.start().await.map_err(|e| ProviderError::Request(e.to_string()))?;
        // The Databento gateway sends a heartbeat every 30 s by default.
        health.on_heartbeat_every(30);
        health.on_connected();
        info!(count = sym_to_id.len(), "EQUS feed: live");

        // Databento's numeric instrument_id is scoped to the session, so the map is rebuilt
        // from each session's symbol mappings.
        let mut dbn_to_id: HashMap<u32, i64> = HashMap::new();
        let mut pending: Vec<String> = Vec::new();

        loop {
            // Subscribe outside the select: a dropped partial subscribe closes the connection.
            if !pending.is_empty() {
                info!(count = pending.len(), "EQUS feed: subscribing new symbols");
                subscribe(&mut client, std::mem::take(&mut pending)).await?;
            }

            tokio::select! {
                changes = add_rx.recv() => match changes {
                    // The live protocol has no unsubscribe. A dropped symbol keeps streaming
                    // until the next session, but its records are no longer mapped.
                    Some(changes) => {
                        let removed = changes.removed.clone();
                        let (_, new) = changes.apply(&mut sym_to_id);
                        dbn_to_id.retain(|_, ours| !removed.contains(ours));
                        pending.extend(new);
                    }
                    None => std::future::pending::<()>().await,
                },
                rec = client.next_record() => {
                    let rec = rec.map_err(|e| ProviderError::Request(e.to_string()))?;
                    let Some(rec) = rec else { break };
                    health.on_check();

                    if let Some(sm) = rec.get::<dbn::SymbolMappingMsg>() {
                        if let Ok(sym) = sm.stype_out_symbol() {
                            if let Some(&our_id) = sym_to_id.get(sym) {
                                dbn_to_id.insert(sm.hd.instrument_id, our_id);
                            }
                        }
                        continue;
                    }

                    if let Some(q) = rec.get::<dbn::Mbp1Msg>() {
                        let level = &q.levels[0];
                        let (Some(bid), Some(ask)) = (px(level.bid_px), px(level.ask_px)) else { continue };
                        let Some(&instrument_id) = dbn_to_id.get(&q.hd.instrument_id) else { continue };
                        let quote = Quote {
                            instrument_id,
                            bid,
                            ask,
                            bid_size: level.bid_sz,
                            ask_size: level.ask_sz,
                            ts_recv: Utc::now(),
                            source_code: SOURCE_CODE,
                            last: None,
                            delayed: false,
                        };
                        health.on_event();
                        if out.send(quote).await.is_err() {
                            warn!("EQUS feed: mark router gone, ending session");
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

async fn subscribe(client: &mut LiveClient, symbols: Vec<String>) -> Result<(), ProviderError> {
    client
        .subscribe(Subscription::builder().symbols(symbols).schema(Schema::Mbp1).stype_in(SType::RawSymbol).build())
        .await
        .map_err(|e| ProviderError::Request(e.to_string()))
}

/// Fixed-point Databento price as f64, or `None` when undefined.
fn px(v: i64) -> Option<f64> {
    (v != UNDEF_PRICE).then_some(v as f64 / 1e9)
}

/// Official US stock closes from EQUS.SUMMARY, on the Databento credential.
pub struct EquityCloses(dbhist::Hist);

impl EquityCloses {
    pub fn new(api_key: String) -> Self {
        Self(dbhist::Hist::new(api_key, CLOSE_DATASET, SOURCE_CODE))
    }
}

#[async_trait::async_trait]
impl crate::md::closes::CloseSource for EquityCloses {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn close(&self, inst: &InstrumentRef, session: chrono::NaiveDate) -> Result<Option<(f64, crate::md::closes::CloseKind)>, String> {
        let Some(raw) = us_equity_symbol(inst, US_EQUITY_MICS) else { return Ok(None) };
        Ok(self.0.daily_close(&raw, session).await?.map(|px| (px, crate::md::closes::CloseKind::OfficialClose)))
    }
}

/// US stock bar history from EQUS.MINI, on the Databento credential.
pub struct EquityBars(dbhist::Hist);

impl EquityBars {
    pub fn new(api_key: String) -> Self {
        Self(dbhist::Hist::new(api_key, LIVE_DATASET, SOURCE_CODE))
    }
}

#[async_trait::async_trait]
impl BarSource for EquityBars {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn bars(&self, inst: &InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, FetchError> {
        let Some(raw) = us_equity_symbol(inst, US_EQUITY_MICS) else { return Ok(Vec::new()) };
        self.0.bars(&raw, tier, from, to).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(symbol: &str, venue: &str, class: &str, asset: &str) -> InstrumentRef {
        InstrumentRef {
            id: 1,
            symbol: symbol.into(),
            instrument_class: Some(class.into()),
            asset_class: Some(asset.into()),
            venue: Some(venue.into()),
        }
    }

    #[test]
    fn a_share_class_space_becomes_a_dot() {
        assert_eq!(to_us_symbol("BRK B").as_deref(), Some("BRK.B"));
        assert_eq!(to_us_symbol("BRK.B").as_deref(), Some("BRK.B"));
        assert_eq!(to_us_symbol("AAPL").as_deref(), Some("AAPL"));
        assert_eq!(to_us_symbol(""), None);
        assert_eq!(to_us_symbol("BTC/USD"), None, "not a US ticker");
        assert_eq!(to_us_symbol("aapl"), None, "the master stores tickers in capitals");
    }

    #[test]
    fn only_us_stocks_on_the_consolidated_venues_are_priced() {
        let feed = DatabentoEquityFeed::new(String::new());
        assert_eq!(feed.feed_symbol_of(&inst("AAPL", "XNAS", "SPOT", "EQUITY")).as_deref(), Some("AAPL"));
        assert_eq!(feed.feed_symbol_of(&inst("BRK B", "XNYS", "SPOT", "EQUITY")).as_deref(), Some("BRK.B"));
        assert_eq!(feed.feed_symbol_of(&inst("SAP", "XETR", "SPOT", "EQUITY")), None, "not a US venue");
        assert_eq!(feed.feed_symbol_of(&inst("OTCX", "OTCM", "SPOT", "EQUITY")), None, "EQUS does not cover OTC");
        assert_eq!(feed.feed_symbol_of(&inst("SPY260724P00739000", "OPRA", "OPTION", "EQUITY")), None);
        assert_eq!(feed.feed_symbol_of(&inst("ESZ6", "XCME", "FUTURE", "INDEX")), None);
        assert!(dataprovider::covers(&feed, &inst("MSFT", "XNAS", "SPOT", "EQUITY")));
    }

    #[test]
    fn closes_come_from_the_summary_and_bars_from_the_mini_dataset() {
        let closes = EquityCloses::new("k".into());
        let bars = EquityBars::new("k".into());
        assert_eq!((closes.0.dataset, bars.0.dataset), ("EQUS.SUMMARY", "EQUS.MINI"));
        assert_eq!((closes.0.product, bars.0.product), (SOURCE_CODE, SOURCE_CODE));
        use crate::md::closes::CloseSource;
        assert_eq!(closes.product(), "DATABENTO_EQUS_MINI");
    }

    #[test]
    fn equity_daily_bars_decode_under_the_product() {
        let body = include_str!("testdata/equs_ohlcv_1d.json");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        assert_eq!(dbhist::parse_daily_close(body, day).unwrap(), Some(254.31));
        let bars = dbhist::parse_bars(body, SOURCE_CODE).unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].product, "DATABENTO_EQUS_MINI");
        assert_eq!(bars[0].volume, Some(48_211_903.0));
    }

    #[test]
    fn equs_keeps_its_names() {
        assert_eq!((LABEL, STREAM_CODE, SOURCE_CODE, HEALTH_SCOPE), ("DATABENTO/EQUS", "databento-equs", "DATABENTO_EQUS_MINI", "EQUS"));
    }
}
