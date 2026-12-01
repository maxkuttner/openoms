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
use crate::md::bars::{Bar, BarOrigin, BarSource, BarTier, FetchError};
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
// Official closes from Databento's historical API
// ---------------------------------------------------------------------------

/// Databento's historical timeseries endpoint (HTTP, basic auth with the key).
const HIST_URL: &str = "https://hist.databento.com/v0/timeseries.get_range";

/// One option's `ohlcv-1d` bar for `session`, as JSON lines.
///
/// Why `ohlcv-1d` and not `statistics`: OPRA's statistics carry open interest,
/// not a closing price, and OPRA has no settlement. The daily bar's close is
/// the last consolidated trade of the session, which is what an option's
/// "close" is (what IBKR's daily bar reports too). Bars are dated by UTC day,
/// which holds OPRA's whole session. No trade that day = no bar = no close.
pub(crate) fn daily_close_query(raw_symbol: &str, session: chrono::NaiveDate) -> Vec<(&'static str, String)> {
    vec![
        ("dataset", OPRA_DATASET.to_string()),
        ("schema", "ohlcv-1d".to_string()),
        ("stype_in", "raw_symbol".to_string()),
        ("symbols", raw_symbol.to_string()),
        ("start", session.to_string()),
        ("end", (session + chrono::Duration::days(1)).to_string()),
        ("encoding", "json".to_string()),
    ]
}

/// A historical query on [`HIST_URL`], percent-encoded (OSI roots are space-padded).
fn hist_url(query: &[(&'static str, String)]) -> String {
    let enc = |v: &str| {
        v.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let q: Vec<String> = query.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect();
    format!("{HIST_URL}?{}", q.join("&"))
}

/// [`daily_close_query`] on [`HIST_URL`].
fn daily_close_url(raw_symbol: &str, session: chrono::NaiveDate) -> String {
    hist_url(&daily_close_query(raw_symbol, session))
}

/// The close of the bar dated `session` in a JSON-lines answer (64-bit fields
/// come as strings; prices are fixed-point 1e-9). A non-record line (an error
/// `{"detail": …}`) is an error.
pub(crate) fn parse_daily_close(body: &str, session: chrono::NaiveDate) -> Result<Option<f64>, String> {
    let want = (crate::md::closes::utc_day_ms(session) as i128) * 1_000_000;
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rec: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("Databento answer unreadable: {e}"))?;
        if let Some(detail) = rec.get("detail") {
            return Err(format!("Databento: {detail}"));
        }
        let ts = |v: &serde_json::Value| match v {
            serde_json::Value::String(s) => s.parse::<i128>().ok(),
            other => other.as_i64().map(i128::from),
        };
        if rec["hd"].get("ts_event").and_then(ts) != Some(want) {
            continue;
        }
        let close = ts(&rec["close"]).filter(|c| *c != UNDEF_PRICE as i128).map(|c| c as f64 / 1e9);
        return Ok(close);
    }
    Ok(None)
}

/// OPRA option closes from Databento's historical API, on the OPRA feed's own credential.
pub struct DatabentoCloses {
    api_key: String,
    http: reqwest::Client,
}

impl DatabentoCloses {
    pub fn new(api_key: String) -> Self {
        Self { api_key, http: crate::md::closes::http_client() }
    }
}

#[async_trait::async_trait]
impl crate::md::closes::CloseSource for DatabentoCloses {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn close(&self, inst: &dataprovider::InstrumentRef, session: chrono::NaiveDate) -> Result<Option<(f64, crate::md::closes::CloseKind)>, String> {
        let feed = DatabentoOpraFeed::new(String::new());
        if !dataprovider::covers(&feed, inst) {
            return Ok(None);
        }
        let Some(raw) = feed.to_feed_symbol(&inst.symbol) else { return Ok(None) };
        let resp = self
            .http
            .get(daily_close_url(&raw, session))
            .basic_auth(&self.api_key, Some(""))
            .send()
            .await
            .map_err(|e| format!("Databento close request failed: {e}"))?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err("Databento rate limited (429); retrying later".into());
        }
        let status = resp.status();
        let body = resp.text().await.map_err(|e| format!("Databento answer unreadable: {e}"))?;
        if !status.is_success() {
            // The body is `{"detail": …}`; never echo the key (it is not in it).
            return Err(format!("Databento answered {status}: {}", parse_daily_close(&body, session).err().unwrap_or_default()));
        }
        Ok(parse_daily_close(&body, session)?.map(|px| (px, crate::md::closes::CloseKind::OfficialClose)))
    }
}


// ---------------------------------------------------------------------------
// Bar history from Databento's historical API
// ---------------------------------------------------------------------------

/// The `ohlcv` schema of a stored tier.
fn bar_schema(tier: BarTier) -> &'static str {
    match tier {
        BarTier::M1 => "ohlcv-1m",
        BarTier::H1 => "ohlcv-1h",
        BarTier::D1 => "ohlcv-1d",
    }
}

/// The historical request for one option's bars of `tier` in `[from, to)`.
fn bars_url(raw_symbol: &str, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    let iso = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    hist_url(&[
        ("dataset", OPRA_DATASET.to_string()),
        ("schema", bar_schema(tier).to_string()),
        ("stype_in", "raw_symbol".to_string()),
        ("symbols", raw_symbol.to_string()),
        ("start", iso(from)),
        ("end", iso(to)),
        ("encoding", "json".to_string()),
    ])
}

/// The bars of a JSON-lines `ohlcv` answer (64-bit fields come as strings,
/// prices fixed-point 1e-9, `ts_event` the bar's start in ns). A line without
/// a record (an error `{"detail": …}`) is an error.
fn parse_bars(body: &str) -> Result<Vec<Bar>, String> {
    let num = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => s.parse::<i128>().ok(),
        other => other.as_i64().map(i128::from),
    };
    let mut out = Vec::new();
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rec: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("Databento answer unreadable: {e}"))?;
        if let Some(detail) = rec.get("detail") {
            return Err(format!("Databento: {detail}"));
        }
        let price = |k: &str| num(&rec[k]).filter(|p| *p != UNDEF_PRICE as i128).map(|p| p as f64 / 1e9);
        let ts = rec["hd"].get("ts_event").and_then(num).ok_or("Databento bar without a time")?;
        let open_time = DateTime::from_timestamp_millis((ts / 1_000_000) as i64).ok_or("Databento bar time out of range")?;
        let (Some(open), Some(high), Some(low), Some(close)) = (price("open"), price("high"), price("low"), price("close")) else { continue };
        out.push(Bar { open_time, open, high, low, close, volume: num(&rec["volume"]).map(|v| v as f64), origin: BarOrigin::Venue, product: SOURCE_CODE.to_string() });
    }
    out.sort_by_key(|b| b.open_time);
    Ok(out)
}

/// OPRA option bar history from Databento's historical API, on the OPRA feed's own credential.
pub struct OpraBars {
    api_key: String,
    http: reqwest::Client,
}

impl OpraBars {
    pub fn new(api_key: String) -> Self {
        Self { api_key, http: crate::md::closes::http_client() }
    }
}

#[async_trait::async_trait]
impl BarSource for OpraBars {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    /// Asks newest first, so a failure keeps the newer bars and says from
    /// where on they are complete; Databento saying the range starts before
    /// its history ends the listing's history there.
    async fn bars(&self, inst: &dataprovider::InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, FetchError> {
        let feed = DatabentoOpraFeed::new(String::new());
        if !dataprovider::covers(&feed, inst) {
            return Ok(Vec::new());
        }
        let Some(raw) = feed.to_feed_symbol(&inst.symbol) else { return Ok(Vec::new()) };
        let mut out: Vec<Bar> = Vec::new();
        // Answered so far: [answered_from, to).
        let mut answered_from = to;
        for (start, end) in crate::md::bars::request_chunks(tier, from, to).into_iter().rev() {
            match self.chunk(&raw, tier, start, end).await {
                Chunk::Bars(page) => out.extend(page.into_iter().filter(|b| b.open_time >= from && b.open_time < to)),
                Chunk::BeforeHistory => break,
                Chunk::Failed(message) => {
                    out.sort_by_key(|b| b.open_time);
                    let covered = (answered_from < to).then_some((answered_from, to));
                    return Err(FetchError::partial(message, out, covered));
                }
            }
            answered_from = start;
        }
        out.sort_by_key(|b| b.open_time);
        Ok(out)
    }
}

/// One Databento request's answer.
enum Chunk {
    Bars(Vec<Bar>),
    /// The range starts before Databento's history of the dataset: nothing older exists.
    BeforeHistory,
    Failed(String),
}

impl OpraBars {
    async fn chunk(&self, raw: &str, tier: BarTier, start: DateTime<Utc>, end: DateTime<Utc>) -> Chunk {
        let resp = match self.http.get(bars_url(raw, tier, start, end)).basic_auth(&self.api_key, Some("")).send().await {
            Ok(r) => r,
            Err(e) => return Chunk::Failed(format!("Databento bar request failed: {e}")),
        };
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Chunk::Failed("Databento rate limited (429); retrying later".into());
        }
        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) => return Chunk::Failed(format!("Databento answer unreadable: {e}")),
        };
        classify(status, &body)
    }
}

/// What a Databento bar answer means. Out-of-range answers (422) are not
/// failures: a start before the dataset's history ends the history; an end
/// past what is published yet is an empty answer (asked again once the range
/// is no longer settled-recent, see the bars service).
fn classify(status: reqwest::StatusCode, body: &str) -> Chunk {
    if status.is_success() {
        return match parse_bars(body) {
            Ok(b) => Chunk::Bars(b),
            Err(e) => Chunk::Failed(e),
        };
    }
    if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        if body.contains("before_available_start") {
            return Chunk::BeforeHistory;
        }
        if body.contains("after_available_end") {
            return Chunk::Bars(Vec::new());
        }
    }
    Chunk::Failed(format!("Databento answered {status}: {}", parse_bars(body).err().unwrap_or_default()))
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
