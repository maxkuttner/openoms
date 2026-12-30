//! Alpaca market data for US stocks: live SIP quotes, closes and bar history, on the
//! connection's own keys.
//!
//! * Live quotes come from the SIP stream, the consolidated tape. Only an Algo Trader Plus
//!   plan may open it. Alpaca refuses a Basic plan with error 409. The OMS never falls back
//!   to the free IEX stream, because one exchange's book is not the US price.
//! * Closes and bars come from SIP history (`/v2/stocks/{symbol}/bars?feed=sip`).
//!   Every plan may read it once it is 15 minutes old.
//!
//! The feed runs as the connector's `ConnectionFeed` while any Alpaca connection is
//! registered. `connect` leaves each connection's keys in a process-wide slot.
//! The feed reads it at the start of every session, LIVE keys first.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, InstrumentRef, LiveQuoteFeed, LiveSink, Priority, ProviderError, Quote,
    SymbolChanges,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{info, warn};

use crate::md::bars::{Bar, BarOrigin, BarSource, BarTier, FetchError};
use crate::md::closes::CloseKind;
use crate::md::equs::{to_us_symbol, us_equity_candidates, us_equity_symbol};
use crate::md::products::ALPACA_MICS;

/// The product code: the `Quote.source_code`, the close and bar sources' product and the stream-health code.
pub const SOURCE_CODE: &str = "ALPACA";

/// Its supervisor's name in the stream registry and logs.
pub const LABEL: &str = "ALPACA/QUOTES";

/// The `StreamRegistry` key of the running feed.
pub const STREAM_CODE: &str = "alpaca-quotes";

const SIP_STREAM: &str = "wss://stream.data.alpaca.markets/v2/sip";
const DATA_BASE: &str = "https://data.alpaca.markets";

/// How often the session pings. Alpaca sends nothing between quotes, and a closed market has none.
const PING_SECS: u64 = 20;

/// Alpaca refuses SIP data newer than this to a Basic plan.
const RECENT_SIP: i64 = 16;

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

type Keys = (String, String);

fn slot() -> &'static RwLock<HashMap<&'static str, Keys>> {
    static SLOT: OnceLock<RwLock<HashMap<&'static str, Keys>>> = OnceLock::new();
    SLOT.get_or_init(Default::default)
}

/// Keeps a connection's keys for market data. `connect` calls it for each environment.
pub(crate) fn remember_keys(env: &'static str, key: String, secret: String) {
    slot().write().unwrap_or_else(|e| e.into_inner()).insert(env, (key, secret));
}

/// The keys the feed uses: LIVE's if a LIVE connection exists, else PAPER's.
/// Both read the same market data. The plan belongs to the account owner.
fn keys() -> Option<Keys> {
    let g = slot().read().unwrap_or_else(|e| e.into_inner());
    g.get("LIVE").or_else(|| g.get("PAPER")).cloned()
}

/// Forgets every key. Runs when the feed stops because no Alpaca connection is left.
pub fn forget_keys() {
    slot().write().unwrap_or_else(|e| e.into_inner()).clear();
}

const NO_KEYS: &str = "no Alpaca connection is registered";

// ---------------------------------------------------------------------------
// Live quotes
// ---------------------------------------------------------------------------

/// Alpaca's SIP quote stream.
pub struct AlpacaQuotes;

impl DataProvider for AlpacaQuotes {
    fn code(&self) -> &'static str {
        SOURCE_CODE
    }
}

impl FeedSymbology for AlpacaQuotes {
    fn candidates(&self) -> InstrumentFilter {
        us_equity_candidates()
    }

    fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
        to_us_symbol(symbol)
    }

    fn feed_symbol_of(&self, i: &InstrumentRef) -> Option<String> {
        us_equity_symbol(i, ALPACA_MICS)
    }
}

/// One message of a stream frame. Alpaca sends every frame as a JSON array.
#[derive(Debug, PartialEq)]
enum Msg {
    Success(String),
    Error(i64, String),
    Quote { symbol: String, bid: f64, ask: f64, bid_size: u32, ask_size: u32 },
    Other,
}

fn parse_frame(text: &str) -> Result<Vec<Msg>, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("Alpaca stream frame unreadable: {e}"))?;
    let items = match v {
        serde_json::Value::Array(items) => items,
        one => vec![one],
    };
    Ok(items
        .iter()
        .map(|m| match m["T"].as_str() {
            Some("success") => Msg::Success(m["msg"].as_str().unwrap_or_default().to_string()),
            Some("error") => Msg::Error(m["code"].as_i64().unwrap_or_default(), m["msg"].as_str().unwrap_or_default().to_string()),
            Some("q") => match (m["S"].as_str(), m["bp"].as_f64(), m["ap"].as_f64()) {
                (Some(s), Some(bid), Some(ask)) => Msg::Quote {
                    symbol: s.to_string(),
                    bid,
                    ask,
                    bid_size: m["bs"].as_f64().unwrap_or_default().max(0.0) as u32,
                    ask_size: m["as"].as_f64().unwrap_or_default().max(0.0) as u32,
                },
                _ => Msg::Other,
            },
            _ => Msg::Other,
        })
        .collect())
}

/// What an Alpaca stream error means for the session.
fn stream_error(code: i64, msg: &str) -> ProviderError {
    match code {
        409 => ProviderError::Config(format!(
            "Alpaca refused SIP ({msg}): live US stock prices need Algo Trader Plus. Closes and history still work. Rank another source first for live prices."
        )),
        406 => ProviderError::Request(format!(
            "Alpaca allows one market-data stream per account ({msg}). Another program is streaming on these keys."
        )),
        402 => ProviderError::Config(format!("Alpaca refused the keys ({msg})")),
        _ => ProviderError::Request(format!("Alpaca stream error {code}: {msg}")),
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, v: serde_json::Value) -> Result<(), ProviderError> {
    ws.send(Message::Text(v.to_string())).await.map_err(|e| ProviderError::Request(e.to_string()))
}

async fn change(ws: &mut Ws, action: &str, symbols: Vec<String>) -> Result<(), ProviderError> {
    if symbols.is_empty() {
        return Ok(());
    }
    send(ws, serde_json::json!({ "action": action, "quotes": symbols })).await
}

/// Reads frames until Alpaca confirms `want` (for example "authenticated"). An error message ends the session.
async fn await_success(ws: &mut Ws, want: &str) -> Result<(), ProviderError> {
    while let Some(msg) = ws.next().await {
        let Message::Text(text) = msg.map_err(|e| ProviderError::Request(e.to_string()))? else { continue };
        for m in parse_frame(&text).map_err(ProviderError::Request)? {
            match m {
                Msg::Success(s) if s == want => return Ok(()),
                Msg::Error(code, msg) => return Err(stream_error(code, &msg)),
                _ => {}
            }
        }
    }
    Err(ProviderError::Request(format!("Alpaca stream closed before \"{want}\"")))
}

#[async_trait::async_trait]
impl LiveQuoteFeed for AlpacaQuotes {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        _events: &LiveSink,
    ) -> Result<(), ProviderError> {
        let (key, secret) = keys().ok_or_else(|| ProviderError::Config(NO_KEYS.into()))?;
        let mut sym_to_id = dataprovider::symbol_ids(symbols);

        let (mut ws, _) = connect_async(SIP_STREAM).await.map_err(|e| ProviderError::Request(e.to_string()))?;
        await_success(&mut ws, "connected").await?;
        send(&mut ws, serde_json::json!({ "action": "auth", "key": key, "secret": secret })).await?;
        await_success(&mut ws, "authenticated").await?;
        change(&mut ws, "subscribe", sym_to_id.keys().cloned().collect()).await?;
        health.on_heartbeat_every(PING_SECS);
        health.on_connected();
        info!(count = sym_to_id.len(), "Alpaca SIP feed: live");

        let mut ping = tokio::time::interval(std::time::Duration::from_secs(PING_SECS));
        loop {
            let text = tokio::select! {
                _ = ping.tick() => {
                    ws.send(Message::Ping(Vec::new())).await.map_err(|e| ProviderError::Request(e.to_string()))?;
                    continue;
                }
                changes = add_rx.recv() => {
                    match changes {
                        Some(changes) => {
                            let (gone, new) = changes.apply(&mut sym_to_id);
                            info!(added = new.len(), removed = gone.len(), "Alpaca SIP feed: changing symbols");
                            change(&mut ws, "unsubscribe", gone).await?;
                            change(&mut ws, "subscribe", new).await?;
                        }
                        None => std::future::pending::<()>().await,
                    }
                    continue;
                }
                msg = ws.next() => {
                    let Some(msg) = msg else { break };
                    health.on_check();
                    match msg.map_err(|e| ProviderError::Request(e.to_string()))? {
                        Message::Text(t) => t,
                        Message::Ping(p) => {
                            ws.send(Message::Pong(p)).await.map_err(|e| ProviderError::Request(e.to_string()))?;
                            continue;
                        }
                        Message::Close(_) => break,
                        _ => continue,
                    }
                }
            };
            let msgs = match parse_frame(&text) {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "Alpaca SIP feed: frame skipped");
                    continue;
                }
            };
            for m in msgs {
                match m {
                    Msg::Error(code, msg) => return Err(stream_error(code, &msg)),
                    Msg::Quote { symbol, bid, ask, bid_size, ask_size } => {
                        let Some(&instrument_id) = sym_to_id.get(&symbol) else { continue };
                        let quote = Quote { instrument_id, bid, ask, bid_size, ask_size, ts_recv: Utc::now(), source_code: SOURCE_CODE, last: None, delayed: false };
                        health.on_event();
                        if out.send(quote).await.is_err() {
                            warn!("Alpaca SIP feed: mark router gone, ending session");
                            return Ok(());
                        }
                    }
                    Msg::Success(_) | Msg::Other => {}
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SIP history: closes and bars
// ---------------------------------------------------------------------------

fn timeframe(tier: BarTier) -> &'static str {
    match tier {
        BarTier::M1 => "1Min",
        BarTier::H1 => "1Hour",
        BarTier::D1 => "1Day",
    }
}

fn iso(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// One page of `symbol`'s SIP bars of `tier` in `[from, to)`, unadjusted.
fn bars_url(symbol: &str, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>, page: Option<&str>) -> String {
    let mut url = format!(
        "{DATA_BASE}/v2/stocks/{symbol}/bars?timeframe={}&start={}&end={}&feed=sip&adjustment=raw&limit=10000&sort=asc",
        timeframe(tier),
        iso(from),
        iso(to)
    );
    if let Some(token) = page {
        url.push_str("&page_token=");
        url.push_str(token);
    }
    url
}

/// The New York session date of a daily bar. Alpaca stamps it at New York midnight (04:00 or 05:00 UTC).
fn session_of(t: DateTime<Utc>) -> NaiveDate {
    (t + Duration::hours(12)).date_naive()
}

/// The bars of one answer and the next page's token.
/// A daily bar opens at its session date, 00:00 UTC, as the bar store expects.
fn parse_bars(body: &str, tier: BarTier) -> Result<(Vec<Bar>, Option<String>), String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("Alpaca answer unreadable: {e}"))?;
    let mut out = Vec::new();
    for b in v["bars"].as_array().into_iter().flatten() {
        let Some(t) = b["t"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc)) else { continue };
        let (Some(open), Some(high), Some(low), Some(close)) = (b["o"].as_f64(), b["h"].as_f64(), b["l"].as_f64(), b["c"].as_f64()) else { continue };
        let open_time = match tier {
            BarTier::D1 => Utc.from_utc_datetime(&session_of(t).and_hms_opt(0, 0, 0).expect("midnight exists")),
            _ => t,
        };
        out.push(Bar { open_time, open, high, low, close, volume: b["v"].as_f64(), origin: BarOrigin::Venue, product: SOURCE_CODE.to_string() });
    }
    let next = v["next_page_token"].as_str().filter(|t| !t.is_empty()).map(str::to_string);
    Ok((out, next))
}

/// Alpaca refused data newer than 15 minutes (a Basic plan).
fn is_recent_refusal(status: reqwest::StatusCode, body: &str) -> bool {
    status == reqwest::StatusCode::FORBIDDEN && body.contains("recent SIP")
}

/// SIP history reads.
struct History {
    http: reqwest::Client,
}

impl History {
    fn new() -> Self {
        Self { http: crate::md::closes::http_client() }
    }

    /// Every bar of `tier` in `[from, to)`, through all pages.
    /// A Basic plan is refused the last 15 minutes. The request is asked again once, ending before them.
    async fn range(&self, symbol: &str, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, String> {
        let (key, secret) = keys().ok_or(NO_KEYS)?;
        let mut to = to;
        let mut retried = false;
        let mut page: Option<String> = None;
        let mut out = Vec::new();
        loop {
            if to <= from {
                return Ok(out);
            }
            let resp = self
                .http
                .get(bars_url(symbol, tier, from, to, page.as_deref()))
                .header("APCA-API-KEY-ID", &key)
                .header("APCA-API-SECRET-KEY", &secret)
                .send()
                .await
                .map_err(|e| format!("Alpaca bar request failed: {e}"))?;
            let status = resp.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err("Alpaca rate limited (429); retrying later".into());
            }
            let body = resp.text().await.map_err(|e| format!("Alpaca answer unreadable: {e}"))?;
            if is_recent_refusal(status, &body) && !retried {
                retried = true;
                to = to.min(Utc::now() - Duration::minutes(RECENT_SIP));
                page = None;
                out.clear();
                continue;
            }
            if !status.is_success() {
                // Alpaca explains in `{"message": …}`. The answer never holds the keys.
                let why = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v["message"].as_str().map(str::to_string)).unwrap_or(body);
                return Err(format!("Alpaca answered {status}: {why}"));
            }
            let (bars, next) = parse_bars(&body, tier)?;
            out.extend(bars);
            match next {
                Some(token) => page = Some(token),
                None => return Ok(out),
            }
        }
    }
}

/// US stock closes from Alpaca's SIP daily bars.
pub struct AlpacaCloses(History);

impl AlpacaCloses {
    pub fn new() -> Self {
        Self(History::new())
    }
}

impl Default for AlpacaCloses {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl crate::md::closes::CloseSource for AlpacaCloses {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn close(&self, inst: &InstrumentRef, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, String> {
        let Some(symbol) = us_equity_symbol(inst, ALPACA_MICS) else { return Ok(None) };
        let from = Utc.from_utc_datetime(&session.and_hms_opt(0, 0, 0).expect("midnight exists"));
        let bars = self.0.range(&symbol, BarTier::D1, from, from + Duration::days(1)).await?;
        let day = Utc.from_utc_datetime(&session.and_hms_opt(0, 0, 0).expect("midnight exists"));
        Ok(bars.iter().find(|b| b.open_time == day).map(|b| (b.close, CloseKind::OfficialClose)))
    }
}

/// US stock bar history from Alpaca's SIP bars.
pub struct AlpacaBars(History);

impl AlpacaBars {
    pub fn new() -> Self {
        Self(History::new())
    }
}

impl Default for AlpacaBars {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl BarSource for AlpacaBars {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    /// Asks newest first, chunk by chunk. A failure keeps the newer bars and says from where on they are complete.
    async fn bars(&self, inst: &InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, FetchError> {
        let Some(symbol) = us_equity_symbol(inst, ALPACA_MICS) else { return Ok(Vec::new()) };
        let mut out: Vec<Bar> = Vec::new();
        let mut answered_from = to;
        for (start, end) in crate::md::bars::request_chunks(tier, from, to).into_iter().rev() {
            match self.0.range(&symbol, tier, start, end).await {
                Ok(page) => out.extend(page.into_iter().filter(|b| b.open_time >= from && b.open_time < to)),
                Err(message) => {
                    out.sort_by_key(|b| b.open_time);
                    let covered = (answered_from < to).then_some((answered_from, to));
                    return Err(FetchError::partial(message, out, covered));
                }
            }
            answered_from = start;
        }
        out.sort_by_key(|b| b.open_time);
        out.dedup_by_key(|b| b.open_time);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(symbol: &str, venue: &str, class: &str) -> InstrumentRef {
        InstrumentRef { id: 1, symbol: symbol.into(), instrument_class: Some(class.into()), asset_class: Some("EQUITY".into()), venue: Some(venue.into()) }
    }

    #[test]
    fn the_feed_prices_us_stocks_including_otc_but_no_options() {
        let f = AlpacaQuotes;
        assert_eq!(f.feed_symbol_of(&inst("BRK B", "XNYS", "SPOT")).as_deref(), Some("BRK.B"));
        assert_eq!(f.feed_symbol_of(&inst("OTCX", "OTCM", "SPOT")).as_deref(), Some("OTCX"));
        assert_eq!(f.feed_symbol_of(&inst("SPY260724P00739000", "OPRA", "OPTION")), None);
        assert_eq!(f.feed_symbol_of(&inst("SAP", "XETR", "SPOT")), None);
    }

    #[test]
    fn stream_frames_decode() {
        let text = include_str!("testdata/sip_frames.json");
        let msgs: Vec<Msg> = text.lines().flat_map(|l| parse_frame(l).unwrap()).collect();
        assert_eq!(msgs[0], Msg::Success("connected".into()));
        assert_eq!(msgs[1], Msg::Success("authenticated".into()));
        assert_eq!(msgs[2], Msg::Other, "the subscription answer");
        assert_eq!(msgs[3], Msg::Quote { symbol: "AAPL".into(), bid: 254.3, ask: 254.33, bid_size: 200, ask_size: 100 });
        assert_eq!(msgs[4], Msg::Other, "a trade");
        assert_eq!(msgs[5], Msg::Error(409, "insufficient subscription".into()));
    }

    #[test]
    fn a_basic_plan_refusal_explains_itself() {
        let e = stream_error(409, "insufficient subscription").to_string();
        assert!(e.contains("Algo Trader Plus") && e.contains("Closes and history still work"), "{e}");
        assert!(matches!(stream_error(406, "connection limit exceeded"), ProviderError::Request(_)));
    }

    #[test]
    fn bar_requests_ask_unadjusted_sip_bars() {
        let from = Utc.with_ymd_and_hms(2026, 12, 23, 14, 30, 0).unwrap();
        let url = bars_url("BRK.B", BarTier::M1, from, from + Duration::hours(1), Some("abc"));
        assert_eq!(
            url,
            "https://data.alpaca.markets/v2/stocks/BRK.B/bars?timeframe=1Min&start=2026-12-23T14:30:00Z&end=2026-12-23T15:30:00Z&feed=sip&adjustment=raw&limit=10000&sort=asc&page_token=abc"
        );
        assert!(bars_url("X", BarTier::D1, from, from, None).contains("timeframe=1Day&"));
    }

    #[test]
    fn daily_bars_open_at_their_session_date() {
        let body = include_str!("testdata/sip_bars_1d.json");
        let (bars, next) = parse_bars(body, BarTier::D1).unwrap();
        assert_eq!(next.as_deref(), Some("QUFQTHwyMDI2"));
        assert_eq!(bars.len(), 2);
        // 05:00 UTC (winter) is New York midnight of the 22nd.
        assert_eq!(bars[0].open_time, Utc.with_ymd_and_hms(2026, 12, 22, 0, 0, 0).unwrap());
        assert_eq!(bars[1].open_time, Utc.with_ymd_and_hms(2026, 12, 23, 0, 0, 0).unwrap());
        assert_eq!((bars[1].close, bars[1].volume), (254.31, Some(48211903.0)));
        assert!(bars.iter().all(|b| b.product == "ALPACA" && b.origin == BarOrigin::Venue));
        // Intraday bars keep their own time.
        let (m1, _) = parse_bars(r#"{"bars":[{"t":"2026-12-23T14:30:00Z","o":1,"h":2,"l":0.5,"c":1.5,"v":10}],"next_page_token":null}"#, BarTier::M1).unwrap();
        assert_eq!(m1[0].open_time, Utc.with_ymd_and_hms(2026, 12, 23, 14, 30, 0).unwrap());
        assert!(parse_bars("nope", BarTier::M1).is_err());
    }

    #[test]
    fn summer_daily_bars_also_land_on_their_session() {
        assert_eq!(session_of(Utc.with_ymd_and_hms(2026, 7, 1, 4, 0, 0).unwrap()), NaiveDate::from_ymd_opt(2026, 7, 1).unwrap());
    }

    #[test]
    fn only_a_recent_sip_refusal_is_retried() {
        let body = r#"{"message":"subscription does not permit querying recent SIP data"}"#;
        assert!(is_recent_refusal(reqwest::StatusCode::FORBIDDEN, body));
        assert!(!is_recent_refusal(reqwest::StatusCode::FORBIDDEN, r#"{"message":"forbidden"}"#));
        assert!(!is_recent_refusal(reqwest::StatusCode::OK, body));
    }

    #[test]
    fn keys_prefer_live_and_are_forgotten_when_the_feed_stops() {
        forget_keys();
        assert_eq!(keys(), None);
        remember_keys("PAPER", "pk".into(), "ps".into());
        assert_eq!(keys(), Some(("pk".into(), "ps".into())));
        remember_keys("LIVE", "lk".into(), "ls".into());
        assert_eq!(keys(), Some(("lk".into(), "ls".into())));
        forget_keys();
        assert_eq!(keys(), None);
    }
}
