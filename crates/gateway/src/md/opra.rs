//! Databento OPRA live top-of-book, as a [`LiveQuoteFeed`].
//!
//! Subscribes to `cmbp-1` — the consolidated top-of-book across OPRA's ~16 venues,
//! i.e. the NBBO rather than one publisher's book. (`bbo-1s` is not offered on this
//! dataset; `tcbbo` decodes to the same record but only ticks on trades, which
//! would leave an illiquid contract unmarked for hours.)
//!
//! Everything not specific to Databento's wire format lives elsewhere: the core
//! tells the market data gateway what is held, [`crate::md::session`] decides
//! what this feed subscribes and adds new positions, [`crate::stream_supervisor`]
//! reconnects, and the core's mark router decides what becomes a mark.
//!
//! A price-only vendor, not a connector: it has its own credential and no order
//! side, so it lives here rather than under `connectors/`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use databento::{
    dbn::{self, Schema, SType, UNDEF_PRICE},
    live::Subscription,
    LiveClient,
};
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, LiveQuoteFeed, LiveSink, ProviderError, Quote,
    Priority, SymbolChanges,
};
use crate::md::bars::{BarSource, BarTier, FetchError};
use crate::md::dbhist;
#[cfg(test)]
use crate::md::dbhist::Chunk;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Its supervisor's name in the stream registry and logs.
pub const LABEL: &str = "DATABENTO/OPRA";

/// The `StreamRegistry` key a reload aborts and replaces the running session under.
pub const STREAM_CODE: &str = "databento-opra";

const OPRA_DATASET: &str = "OPRA.PILLAR";
const SOURCE_CODE: &str = "DATABENTO";

/// Fixed tail of an OSI symbol: 6 date + 1 kind + 8 strike.
const OSI_TAIL: usize = 15;

/// `api_key` comes from the credential store (`FeedCredentials::Databento`), not
/// the environment — `LiveClient::builder()` reads `DATABENTO_API_KEY` itself via
/// `.key_from_env()`, so gating the feed's spawn in `serve()` alone would leave it
/// still authenticating from the environment underneath. Threading the key through
/// here and calling `.key(...)` explicitly closes that gap.
pub struct DatabentoOpraFeed {
    api_key: String,
}

impl DatabentoOpraFeed {
    // `const fn` so `feeds::all` (symbology-only, never runs a session) can build
    // one with a placeholder key as a promoted `'static` value.
    pub const fn new(api_key: String) -> Self {
        Self { api_key }
    }
}

impl DataProvider for DatabentoOpraFeed {
    fn code(&self) -> &'static str {
        SOURCE_CODE
    }
}

impl FeedSymbology for DatabentoOpraFeed {
    fn candidates(&self) -> InstrumentFilter {
        InstrumentFilter {
            instrument_class: Some("OPTION"),
            venue: Some("OPRA"),
            ..Default::default()
        }
    }

    /// Compact OSI (how the master stores it, and how Alpaca reports it) → the
    /// space-padded form Databento puts on the wire: root left-justified in 6.
    ///
    /// `SPY260724P00739000` → `SPY   260724P00739000`
    fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
        // A symbol with no room for a root is not an OSI symbol. Guards the
        // underflow the equivalent SQL (`left(symbol, length(symbol) - 15)`) had.
        let split = symbol.len().checked_sub(OSI_TAIL).filter(|&n| n > 0)?;
        let (root, tail) = symbol.split_at(split);
        Some(format!("{root:<6}{tail}"))
    }
}

#[async_trait::async_trait]
impl LiveQuoteFeed for DatabentoOpraFeed {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        _events: &LiveSink,
    ) -> Result<(), ProviderError> {
        // Databento's raw_symbol is the space-padded OSI, stored verbatim in
        // instrument.symbol, so the keys here need no transform.
        let mut sym_to_id = dataprovider::symbol_ids(symbols);

        let mut client = LiveClient::builder()
            .key(self.api_key.clone())
            .map_err(|e| ProviderError::Config(e.to_string()))?
            .dataset(OPRA_DATASET)
            .build()
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;

        subscribe(&mut client, sym_to_id.keys().cloned().collect()).await?;
        client
            .start()
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        // Liveness: the Databento gateway sends a heartbeat every 30s by default.
        health.on_heartbeat_every(30);
        health.on_connected();
        info!("OPRA feed: live");

        // Databento's numeric instrument_id is scoped to (dataset, day) and rotates,
        // so this map is rebuilt from each session's SymbolMappingMsgs and dies with
        // the session. It must live here, outside any future `select!` can drop —
        // losing it mid-session would silently mis-key every subsequent quote.
        let mut dbn_to_id: HashMap<u32, i64> = HashMap::new();
        let mut pending: Vec<String> = Vec::new();

        loop {
            // Subscribe outside the select: `subscribe` is not cancel-safe — the
            // crate warns a dropped partial send makes the gateway reject it and
            // close the connection.
            if !pending.is_empty() {
                info!(count = pending.len(), "OPRA feed: subscribing new symbols");
                subscribe(&mut client, std::mem::take(&mut pending)).await?;
            }

            tokio::select! {
                changes = add_rx.recv() => match changes {
                    // Databento's live protocol has no unsubscribe: a dropped
                    // symbol keeps streaming until the next session, but its
                    // records are no longer mapped, so no quote reaches us.
                    Some(changes) => {
                        let removed = changes.removed.clone();
                        let (_, new) = changes.apply(&mut sym_to_id);
                        dbn_to_id.retain(|_, ours| !removed.contains(ours));
                        pending.extend(new);
                    }
                    // Driver gone; nothing more will be added, but keep streaming.
                    None => std::future::pending::<()>().await,
                },
                // `next_record` is cancel-safe, so losing this branch merely drops it.
                rec = client.next_record() => {
                    let rec = rec.map_err(|e| ProviderError::Request(e.to_string()))?;
                    let Some(rec) = rec else { break };
                    health.on_check();

                    // Symbol mapping: the gateway's numeric id for this session.
                    // Handled in the loop, not once at startup, so symbols added
                    // mid-session get mapped too.
                    if let Some(sm) = rec.get::<dbn::SymbolMappingMsg>() {
                        if let Ok(osi) = sm.stype_out_symbol() {
                            if let Some(&our_id) = sym_to_id.get(osi) {
                                dbn_to_id.insert(sm.hd.instrument_id, our_id);
                            }
                        }
                        continue;
                    }

                    if let Some(q) = rec.get::<dbn::Cmbp1Msg>() {
                        let level = &q.levels[0];
                        let (Some(bid), Some(ask)) = (px(level.bid_px), px(level.ask_px)) else {
                            continue;
                        };
                        let Some(&instrument_id) = dbn_to_id.get(&q.hd.instrument_id) else {
                            continue; // quote for something we never mapped
                        };
                        let quote = Quote {
                            instrument_id,
                            bid,
                            ask,
                            bid_size: level.bid_sz,
                            ask_size: level.ask_sz,
                            ts_recv: chrono::Utc::now(),
                            source_code: SOURCE_CODE,
                            last: None,
                            delayed: false,
                        };
                        health.on_event();
                        if out.send(quote).await.is_err() {
                            warn!("OPRA feed: mark router gone, ending session");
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
        .subscribe(
            Subscription::builder()
                .symbols(symbols)
                .schema(Schema::Cmbp1)
                .stype_in(SType::RawSymbol)
                .build(),
        )
        .await
        .map_err(|e| ProviderError::Request(e.to_string()))
}

/// Fixed-point Databento price → f64, or `None` when undefined.
fn px(v: i64) -> Option<f64> {
    (v != UNDEF_PRICE).then_some(v as f64 / 1e9)
}

// ---------------------------------------------------------------------------
// Official closes and bar history from Databento's historical API
// ---------------------------------------------------------------------------

/// One option's `ohlcv-1d` bar for `session`.
///
/// Why `ohlcv-1d` and not `statistics`: OPRA's statistics carry open interest,
/// not a closing price, and OPRA has no settlement. The daily bar's close is
/// the last consolidated trade of the session, which is what an option's
/// "close" is (what IBKR's daily bar reports too). Bars are dated by UTC day,
/// which holds OPRA's whole session. No trade that day = no bar = no close.
#[cfg(test)]
fn daily_close_query(raw_symbol: &str, session: chrono::NaiveDate) -> Vec<(&'static str, String)> {
    dbhist::daily_close_query(OPRA_DATASET, raw_symbol, session)
}

#[cfg(test)]
fn daily_close_url(raw_symbol: &str, session: chrono::NaiveDate) -> String {
    dbhist::hist_url(&daily_close_query(raw_symbol, session))
}

#[cfg(test)]
fn parse_daily_close(body: &str, session: chrono::NaiveDate) -> Result<Option<f64>, String> {
    dbhist::parse_daily_close(body, session)
}

#[cfg(test)]
fn bars_url(raw_symbol: &str, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    dbhist::bars_url(OPRA_DATASET, raw_symbol, tier, from, to)
}

#[cfg(test)]
fn parse_bars(body: &str) -> Result<Vec<crate::md::bars::Bar>, String> {
    dbhist::parse_bars(body, SOURCE_CODE)
}

#[cfg(test)]
fn classify(status: reqwest::StatusCode, body: &str) -> Chunk {
    dbhist::classify(status, body, SOURCE_CODE)
}

/// OPRA option closes from Databento's historical API, on the OPRA feed's own credential.
pub struct DatabentoCloses(dbhist::Hist);

impl DatabentoCloses {
    pub fn new(api_key: String) -> Self {
        Self(dbhist::Hist::new(api_key, OPRA_DATASET, SOURCE_CODE))
    }
}

#[async_trait::async_trait]
impl crate::md::closes::CloseSource for DatabentoCloses {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn close(&self, inst: &dataprovider::InstrumentRef, session: chrono::NaiveDate) -> Result<Option<(f64, crate::md::closes::CloseKind)>, String> {
        let feed = DatabentoOpraFeed::new(String::new());
        let Some(raw) = feed.feed_symbol_of(inst) else { return Ok(None) };
        Ok(self.0.daily_close(&raw, session).await?.map(|px| (px, crate::md::closes::CloseKind::OfficialClose)))
    }
}

/// OPRA option bar history from Databento's historical API, on the OPRA feed's own credential.
pub struct OpraBars(dbhist::Hist);

impl OpraBars {
    pub fn new(api_key: String) -> Self {
        Self(dbhist::Hist::new(api_key, OPRA_DATASET, SOURCE_CODE))
    }
}

#[async_trait::async_trait]
impl BarSource for OpraBars {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn bars(&self, inst: &dataprovider::InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<crate::md::bars::Bar>, FetchError> {
        let feed = DatabentoOpraFeed::new(String::new());
        let Some(raw) = feed.feed_symbol_of(inst) else { return Ok(Vec::new()) };
        self.0.bars(&raw, tier, from, to).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reload finds the running OPRA session by these, and the health badge
    /// and logs name it by them.
    #[test]
    fn opra_keeps_its_names() {
        assert_eq!(LABEL, "DATABENTO/OPRA");
        assert_eq!(STREAM_CODE, "databento-opra");
    }

    /// The api_key is irrelevant to symbol/candidate logic — a fixed placeholder
    /// keeps every test below focused on what it actually checks.
    fn feed() -> DatabentoOpraFeed {
        DatabentoOpraFeed::new("test-key".to_string())
    }

    /// The case that motivates the whole transform: a 3-char root gets padded to 6
    /// so the wire symbol matches what Databento publishes.
    #[test]
    fn pads_short_root_to_six() {
        assert_eq!(
            feed().to_feed_symbol("SPY260724P00739000").as_deref(),
            Some("SPY   260724P00739000")
        );
    }

    /// A root already 6 wide is unchanged — no padding, no truncation.
    #[test]
    fn leaves_full_width_root_alone() {
        assert_eq!(
            feed().to_feed_symbol("BRKB  260116C00500000").as_deref(),
            Some("BRKB  260116C00500000")
        );
    }

    /// Output is always root(6) + tail(15). Anything else would silently fail to
    /// match on the wire rather than erroring.
    #[test]
    fn output_is_always_21_chars() {
        for s in ["A260724P00739000", "SPY260724P00739000", "SPXW  260724C05000000"] {
            let out = feed().to_feed_symbol(s).expect("valid OSI");
            assert_eq!(out.len(), 6 + OSI_TAIL, "{s} → {out:?}");
        }
    }

    /// Too short to carry a root: declined, not padded into nonsense. The SQL this
    /// replaced would have underflowed on `length(symbol) - 15`.
    #[test]
    fn declines_symbol_with_no_room_for_root() {
        assert_eq!(feed().to_feed_symbol("260724P00739000"), None);
        assert_eq!(feed().to_feed_symbol("SPY"), None);
        assert_eq!(feed().to_feed_symbol(""), None);
    }

    #[test]
    fn candidates_scope_to_opra_options() {
        let f = feed().candidates();
        assert_eq!(f.instrument_class, Some("OPTION"));
        assert_eq!(f.venue, Some("OPRA"));
        assert_eq!(f.asset_class, None);
    }

    #[test]
    fn databento_daily_close_parses() {
        let body = include_str!("testdata/opra_ohlcv_1d.json");
        assert_eq!(parse_daily_close(body, day(24)).unwrap(), Some(2.37));
        // A bar dated another day is not this day's close; no trade, no bar.
        assert_eq!(parse_daily_close(body, day(23)).unwrap(), None);
        assert_eq!(parse_daily_close("", day(24)).unwrap(), None, "no bar for the date");
        assert!(parse_daily_close(r#"{"detail":"Authentication failed."}"#, day(24)).is_err());
    }

    #[test]
    fn the_close_request_asks_one_symbols_daily_bar() {
        let q = daily_close_query("SPY   260724P00739000", day(24));
        let get = |k: &str| q.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("dataset"), Some("OPRA.PILLAR"));
        assert_eq!(get("schema"), Some("ohlcv-1d"));
        assert_eq!(get("stype_in"), Some("raw_symbol"));
        assert_eq!(get("symbols"), Some("SPY   260724P00739000"));
        assert_eq!(get("start"), Some("2026-11-24"));
        assert_eq!(get("end"), Some("2026-11-25"));
        assert_eq!(get("encoding"), Some("json"));
        assert!(daily_close_url("SPY   260724P00739000", day(24)).contains("symbols=SPY%20%20%20260724P00739000&"));
    }

    #[test]
    fn opra_bars_use_ohlcv_schema() {
        use crate::md::bars::BarTier;
        let (from, to) = (utc(2026, 11, 24, 14), utc(2026, 11, 24, 16));
        let url = bars_url("SPY   260724P00739000", BarTier::H1, from, to);
        assert!(url.contains("schema=ohlcv-1h&"), "{url}");
        assert!(url.contains("symbols=SPY%20%20%20260724P00739000&"), "{url}");
        assert!(url.contains("start=2026-11-24T14%3A00%3A00Z&end=2026-11-24T16%3A00%3A00Z"), "{url}");
        assert!(bars_url("X", BarTier::M1, from, to).contains("schema=ohlcv-1m&"));
        assert!(bars_url("X", BarTier::D1, from, to).contains("schema=ohlcv-1d&"));
    }

    #[test]
    fn opra_bars_chunk_by_tier() {
        use crate::md::bars::{request_chunks, BarTier};
        let from = utc(2026, 1, 1, 0);
        let n = |tier, days| request_chunks(tier, from, from + chrono::Duration::days(days)).len();
        assert_eq!((n(BarTier::M1, 3), n(BarTier::H1, 45), n(BarTier::D1, 400), n(BarTier::D1, 100)), (3, 2, 2, 1));
        let chunks = request_chunks(BarTier::M1, from, from + chrono::Duration::hours(50));
        assert_eq!(chunks.last().unwrap().1, from + chrono::Duration::hours(50), "the last window ends at `to`");
        assert!(chunks.windows(2).all(|w| w[0].1 == w[1].0), "no gap, no overlap");
    }

    /// Out-of-range answers are not failures: before the dataset's history
    /// ends the history; past what is published is empty; others fail.
    #[test]
    fn opra_bar_answers_classify() {
        use reqwest::StatusCode;
        let before = r#"{"detail":{"case":"data_start_before_available_start","message":"x"}}"#;
        let after = r#"{"detail":{"case":"data_end_after_available_end","message":"x"}}"#;
        assert!(matches!(classify(StatusCode::UNPROCESSABLE_ENTITY, before), Chunk::BeforeHistory));
        assert!(matches!(classify(StatusCode::UNPROCESSABLE_ENTITY, after), Chunk::Bars(b) if b.is_empty()));
        assert!(matches!(classify(StatusCode::UNPROCESSABLE_ENTITY, r#"{"detail":"bad symbol"}"#), Chunk::Failed(_)));
        assert!(matches!(classify(StatusCode::INTERNAL_SERVER_ERROR, ""), Chunk::Failed(_)));
        assert!(matches!(classify(StatusCode::OK, ""), Chunk::Bars(b) if b.is_empty()));
    }

    #[test]
    fn opra_bars_decode() {
        let body = include_str!("testdata/opra_ohlcv_1h.json");
        let bars = parse_bars(body).unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].open_time, utc(2026, 11, 24, 14));
        assert_eq!((bars[0].open, bars[0].high, bars[0].low, bars[0].close, bars[0].volume), (2.15, 2.41, 1.98, 2.37, Some(412.0)));
        assert_eq!(bars[1].open_time, utc(2026, 11, 24, 15));
        assert!(bars.iter().all(|b| b.origin == crate::md::bars::BarOrigin::Venue && b.product == "DATABENTO"));
        assert!(parse_bars("").unwrap().is_empty());
        assert!(parse_bars(r#"{"detail":"Authentication failed."}"#).is_err());
    }

    fn utc(y: i32, m: u32, d: u32, h: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, y, m, d, h, 0, 0).unwrap()
    }

    fn day(d: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
    }
}
