//! Binance spot top-of-book, as a [`LiveQuoteFeed`].
//!
//! Subscribes to `<pair>@bookTicker` — best bid/ask pushed on every change — plus
//! `<pair>@trade` and `<pair>@depth20@100ms` for the live tape and book. This
//! is a public stream: no key, no signing, nothing in common with the authenticated
//! WS-API the order stream uses (`binance_stream.rs`).
//!
//! **Production, deliberately, even though orders route to testnet.** Testnet runs
//! its own synthetic book, so marking against it would value positions at prices no
//! one can trade. Real prices make the mark meaningful; P&L against a testnet fill
//! is meaningless either way, so the choice is between a useful number and a
//! useless one.

use std::collections::{BTreeSet, HashMap};

use chrono::Utc;
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, LiveQuoteFeed, LiveSink, MarketEvent, ProviderError, Quote,
    Priority, Side, SymbolChanges, Trade, TradeStream, BookSnapshot,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{info, warn};

/// Public market-data endpoint: the combined `/stream` (every message is
/// `{"stream":..,"data":..}`), because a depth frame carries no symbol and can
/// only be routed by its stream name. SUBSCRIBE and UNSUBSCRIBE still work on
/// it, so symbols can be added and dropped mid-session.
const WS_URL: &str = "wss://stream.binance.com:9443/stream";
const SOURCE_CODE: &str = "BINANCE";

/// Override the endpoint — for pointing at a mock, or at testnet's book if you ever
/// want marks consistent with testnet fills rather than with the real market.
/// Setting it to an unreachable host is also how the failover path gets exercised
/// without unplugging anything.
fn ws_url() -> String {
    std::env::var("BINANCE_FEED_WS_URL").unwrap_or_else(|_| WS_URL.to_string())
}

pub struct BinanceFeed;

impl DataProvider for BinanceFeed {
    fn code(&self) -> &'static str {
        SOURCE_CODE
    }
}

impl FeedSymbology for BinanceFeed {
    /// Only the pairs Binance itself lists. Scoped to the venue because this feed
    /// is the exchange's own book — unlike Bybit, it has no claim on a pair listed
    /// somewhere else.
    fn candidates(&self) -> InstrumentFilter {
        InstrumentFilter {
            instrument_class: Some("SPOT"),
            asset_class: Some("CRYPTO"),
            venue: Some("BINANCE"),
        }
    }

    /// Identity: the master symbol *is* the pair, and matches the uppercase `s`
    /// field Binance sends. (The lowercasing for the subscribe frame happens at
    /// subscribe time in `run_session` — it is wire framing, not identity.)
    fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
        Some(symbol.to_string())
    }
}

#[async_trait::async_trait]
impl LiveQuoteFeed for BinanceFeed {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        events: &LiveSink,
    ) -> Result<(), ProviderError> {
        run_on(&ws_url(), symbols, out, add_rx, health, events).await
    }
}

/// Which listings' trade streams are live this session, as signalled to the
/// hub ([`MarketEvent::TradeStream`]): open once Binance acks the SUBSCRIBE
/// (prints flow from then on), closed on UNSUBSCRIBE, and every open one
/// closed when the session ends, however it ends (on drop).
struct TradeStreams {
    live: LiveSink,
    open: BTreeSet<i64>,
    /// SUBSCRIBE requests awaiting their ack, by request id.
    pending: HashMap<u64, Vec<i64>>,
}

impl TradeStreams {
    fn new(live: LiveSink) -> Self {
        Self { live, open: BTreeSet::new(), pending: HashMap::new() }
    }

    fn signal(&self, instrument_id: i64, open: bool) {
        self.live.send(MarketEvent::TradeStream(TradeStream { instrument_id, source_code: SOURCE_CODE, open, ts: Utc::now() }));
    }

    fn open(&mut self, id: i64) {
        if self.open.insert(id) {
            self.signal(id, true);
        }
    }

    fn close(&mut self, id: i64) {
        if self.open.remove(&id) {
            self.signal(id, false);
        }
    }

    /// Binance answered request `req`: on success its listings still
    /// subscribed (`current`) are live.
    fn answered(&mut self, req: u64, ok: bool, current: &HashMap<String, i64>) {
        let Some(ids) = self.pending.remove(&req) else { return };
        if !ok {
            return;
        }
        for id in ids {
            if current.values().any(|i| *i == id) {
                self.open(id);
            }
        }
    }
}

impl Drop for TradeStreams {
    fn drop(&mut self) {
        for id in std::mem::take(&mut self.open) {
            self.signal(id, false);
        }
    }
}

/// One session against `url`.
async fn run_on(
    url: &str,
    symbols: HashMap<String, (i64, Priority)>,
    out: &mpsc::Sender<Quote>,
    add_rx: &mut mpsc::Receiver<SymbolChanges>,
    health: &dyn FeedHealth,
    events: &LiveSink,
) -> Result<(), ProviderError> {
    {
        // Keys are the pair as Binance reports it in `s` (uppercase, e.g. SOLUSDT).
        // No line cap: priorities do not matter here.
        let mut sym_to_id = dataprovider::symbol_ids(symbols);
        let mut streams = TradeStreams::new(events.clone());

        let (mut ws, _) = connect_async(url)
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        info!(url = %url, "Binance feed: connected");

        let mut req_id: u64 = 1;
        streams.pending.insert(req_id, sym_to_id.values().copied().collect());
        request(&mut ws, "SUBSCRIBE", sym_to_id.keys().cloned().collect(), &mut req_id).await?;
        // Liveness: Binance pings every few minutes.
        health.on_heartbeat_every(180);
        health.on_connected();
        info!(count = sym_to_id.len(), "Binance feed: live");

        loop {
            let text = tokio::select! {
                changes = add_rx.recv() => {
                    match changes {
                        Some(changes) => apply_changes(&mut ws, &mut sym_to_id, changes, &mut req_id, &mut streams).await?,
                        // Driver gone; nothing more will be added, but keep streaming.
                        None => std::future::pending::<()>().await,
                    }
                    continue;
                }
                msg = ws.next() => {
                    let Some(msg) = msg else { break };
                    health.on_check();
                    match msg.map_err(|e| ProviderError::Request(e.to_string()))? {
                        Message::Text(t) => t,
                        // Binance pings every few minutes and closes the socket if we
                        // do not pong. tungstenite does not answer for us.
                        Message::Ping(p) => {
                            ws.send(Message::Pong(p))
                                .await
                                .map_err(|e| ProviderError::Request(e.to_string()))?;
                            continue;
                        }
                        Message::Close(_) => break,
                        _ => continue,
                    }
                }
            };

            let v: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = %e, raw = %text, "Binance feed: parse failed");
                    continue;
                }
            };

            // SUBSCRIBE acks look like {"result":null,"id":1}: no `stream`.
            let (Some(stream), data) = (v["stream"].as_str(), &v["data"]) else {
                if let Some(req) = v["id"].as_u64() {
                    streams.answered(req, v.get("error").is_none(), &sym_to_id);
                }
                continue;
            };
            let Some((pair, kind)) = split_stream(stream) else { continue };
            let Some(&instrument_id) = sym_to_id.get(&pair) else { continue };
            match kind {
                "trade" => {
                    if let Some(t) = decode_trade(data, instrument_id) {
                        events.send(MarketEvent::Trade(t));
                    }
                    continue;
                }
                "depth20@100ms" => {
                    if let Some(b) = decode_depth(data, instrument_id) {
                        events.send(MarketEvent::Book(b));
                    }
                    continue;
                }
                "bookTicker" => {}
                _ => continue,
            }
            let v = data;

            // bookTicker sends prices as strings; a malformed one is not a reason to
            // drop the session, but it must not become a 0.0 mark either.
            let (Some(bid), Some(ask)) = (num(&v["b"]), num(&v["a"])) else {
                warn!(pair, raw = %text, "Binance feed: unparseable price, skipping");
                continue;
            };

            let quote = Quote {
                instrument_id,
                bid,
                ask,
                bid_size: num(&v["B"]).unwrap_or(0.0) as u32,
                ask_size: num(&v["A"]).unwrap_or(0.0) as u32,
                ts_recv: Utc::now(),
                source_code: SOURCE_CODE,
                last: None,
                delayed: false,
            };
            health.on_event();
            if out.send(quote).await.is_err() {
                warn!("Binance feed: mark router gone, ending session");
                return Ok(());
            }
        }

        Ok(())
    }
}

/// Apply mid-session changes: UNSUBSCRIBE the dropped pairs (all three of
/// their streams), then SUBSCRIBE the new ones. Listings that lose their
/// pair close their trade stream; new pairs open theirs on the ack; a pair
/// that stays subscribed under another listing opens for it at once.
async fn apply_changes<S>(
    ws: &mut S,
    sym_to_id: &mut HashMap<String, i64>,
    changes: SymbolChanges,
    req_id: &mut u64,
    streams: &mut TradeStreams,
) -> Result<(), ProviderError>
where
    S: SinkExt<Message> + Unpin,
    <S as futures_util::Sink<Message>>::Error: std::fmt::Display,
{
    let before: BTreeSet<i64> = sym_to_id.values().copied().collect();
    let (gone, new) = changes.apply(sym_to_id);
    let after: BTreeSet<i64> = sym_to_id.values().copied().collect();
    for id in before.difference(&after) {
        streams.close(*id);
    }
    let new_ids: BTreeSet<i64> = new.iter().filter_map(|p| sym_to_id.get(p).copied()).collect();
    for id in after.difference(&before).filter(|id| !new_ids.contains(id)) {
        streams.open(*id);
    }
    if !new.is_empty() {
        streams.pending.insert(*req_id + u64::from(!gone.is_empty()), new_ids.into_iter().collect());
    }
    if !gone.is_empty() {
        info!(count = gone.len(), "Binance feed: unsubscribing dropped symbols");
    }
    request(ws, "UNSUBSCRIBE", gone, req_id).await?;
    if !new.is_empty() {
        info!(count = new.len(), "Binance feed: subscribing new symbols");
    }
    request(ws, "SUBSCRIBE", new, req_id).await
}

/// SUBSCRIBE or UNSUBSCRIBE every stream of `pairs`.
///
/// Binance wants lowercase stream names (`solusdt@bookTicker`) but reports the pair
/// uppercase in `s`. Our xref stores the uppercase form, so only the request side
/// is lowered.
async fn request<S>(ws: &mut S, method: &str, pairs: Vec<String>, req_id: &mut u64) -> Result<(), ProviderError>
where
    S: SinkExt<Message> + Unpin,
    <S as futures_util::Sink<Message>>::Error: std::fmt::Display,
{
    if pairs.is_empty() {
        return Ok(());
    }
    let params: Vec<String> = pairs
        .iter()
        .flat_map(|p| {
            let p = p.to_lowercase();
            [format!("{p}@bookTicker"), format!("{p}@trade"), format!("{p}@depth20@100ms")]
        })
        .collect();
    let msg = serde_json::json!({ "method": method, "params": params, "id": req_id });
    *req_id += 1;
    ws.send(Message::Text(msg.to_string()))
        .await
        .map_err(|e| ProviderError::Request(e.to_string()))
}

/// `btcusdt@depth20@100ms` -> (`BTCUSDT`, `depth20@100ms`).
fn split_stream(stream: &str) -> Option<(String, &str)> {
    let (pair, kind) = stream.split_once('@')?;
    Some((pair.to_uppercase(), kind))
}

/// Buyer is maker means a seller hit the bid.
fn aggressor(buyer_is_maker: bool) -> Option<Side> {
    Some(if buyer_is_maker { Side::Sell } else { Side::Buy })
}

fn decode_trade(d: &serde_json::Value, instrument_id: i64) -> Option<Trade> {
    Some(Trade {
        instrument_id,
        price: num(&d["p"])?,
        size: num(&d["q"])?,
        aggressor: aggressor(d["m"].as_bool()?),
        ts: chrono::DateTime::from_timestamp_millis(d["T"].as_i64()?)?,
        source_code: SOURCE_CODE,
    })
}

fn levels(v: &serde_json::Value) -> Option<Vec<(f64, f64)>> {
    v.as_array()?.iter().map(|l| Some((num(&l[0])?, num(&l[1])?))).collect()
}

fn decode_depth(d: &serde_json::Value, instrument_id: i64) -> Option<BookSnapshot> {
    Some(BookSnapshot {
        instrument_id,
        bids: levels(&d["bids"])?,
        asks: levels(&d["asks"])?,
        ts: Utc::now(),
        source_code: SOURCE_CODE,
        delayed: false,
    })
}

/// Binance encodes every number as a JSON string.
fn num(v: &serde_json::Value) -> Option<f64> {
    v.as_str()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local stand-in for Binance's combined stream: acks every request,
    /// reports each one received, and closes when told.
    async fn mock_binance() -> (String, mpsc::UnboundedReceiver<serde_json::Value>, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        let (close_tx, mut close_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(t))) = msg else { return };
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        let ack = serde_json::json!({ "result": null, "id": v["id"] });
                        ws.send(Message::Text(ack.to_string())).await.unwrap();
                        let _ = seen_tx.send(v);
                    }
                    _ = &mut close_rx => {
                        let _ = ws.close(None).await;
                        return;
                    }
                }
            }
        });
        (url, seen_rx, close_tx)
    }

    /// Each listing's trade stream is signalled open once Binance acks its
    /// SUBSCRIBE, closed when it is unsubscribed, and every open one closed
    /// when the session ends.
    #[tokio::test]
    async fn binance_signals_trade_streams_open_and_closed() {
        let (url, mut seen, close) = mock_binance().await;
        let signals = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let signals = signals.clone();
            LiveSink::new(move |e| {
                if let MarketEvent::TradeStream(s) = e {
                    signals.lock().unwrap().push((s.instrument_id, s.open));
                }
            })
        };
        let symbols: HashMap<String, (i64, Priority)> =
            [("BTCUSDT".to_string(), (1, Priority::Held)), ("ETHUSDT".to_string(), (2, Priority::Held))].into();
        let (out, _quotes) = mpsc::channel(16);
        let (add_tx, mut add_rx) = mpsc::channel(4);
        let session = tokio::spawn(async move { run_on(&url, symbols, &out, &mut add_rx, &dataprovider::NoFeedHealth, &sink).await });
        let wait = |n: usize| {
            let signals = signals.clone();
            async move {
                for _ in 0..200 {
                    if signals.lock().unwrap().len() >= n {
                        return signals.lock().unwrap().clone();
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("signals: {:?}", signals.lock().unwrap());
            }
        };
        assert_eq!(seen.recv().await.unwrap()["method"], "SUBSCRIBE");
        let mut got = wait(2).await;
        got.sort();
        assert_eq!(got, vec![(1, true), (2, true)]);
        add_tx.send(SymbolChanges { added: HashMap::new(), removed: vec![2] }).await.unwrap();
        assert_eq!(seen.recv().await.unwrap()["method"], "UNSUBSCRIBE");
        assert_eq!(wait(3).await[2], (2, false));
        close.send(()).unwrap();
        session.await.unwrap().unwrap();
        assert_eq!(wait(4).await[3], (1, false));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(signals.lock().unwrap().len(), 4, "nothing closed twice");
    }

    #[test]
    fn parses_binance_string_numbers() {
        let v: serde_json::Value = serde_json::from_str(r#"{"b":"25.35190000"}"#).unwrap();
        assert_eq!(num(&v["b"]), Some(25.3519));
    }

    #[test]
    fn missing_or_malformed_price_is_none() {
        let v: serde_json::Value = serde_json::from_str(r#"{"b":"","a":null}"#).unwrap();
        assert_eq!(num(&v["b"]), None);
        assert_eq!(num(&v["a"]), None);
        assert_eq!(num(&v["nope"]), None);
    }

    /// A real bookTicker frame must yield both sides.
    #[test]
    fn decodes_a_book_ticker_frame() {
        let raw = r#"{"u":400900217,"s":"SOLUSDT","b":"25.35190000","B":"31.21000000","a":"25.36520000","A":"40.66000000"}"#;
        let v: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(v["s"].as_str(), Some("SOLUSDT"));
        assert_eq!(num(&v["b"]), Some(25.3519));
        assert_eq!(num(&v["a"]), Some(25.3652));
    }

    const TRADE: &str = include_str!("testdata/trade.json");
    const DEPTH: &str = include_str!("testdata/depth20.json");

    fn data(raw: &str) -> serde_json::Value {
        let v: serde_json::Value = serde_json::from_str(raw).unwrap();
        v["data"].clone()
    }

    #[test]
    fn decodes_a_trade_frame() {
        let t = decode_trade(&data(TRADE), 7).unwrap();
        assert_eq!((t.instrument_id, t.price, t.size), (7, 91234.5, 0.0025));
        assert_eq!(t.ts.timestamp_millis(), 1764590000120);
        assert_eq!(t.source_code, "BINANCE");
    }

    #[test]
    fn aggressor_from_maker_flag() {
        use dataprovider::Side;
        assert_eq!(aggressor(true), Some(Side::Sell));
        assert_eq!(aggressor(false), Some(Side::Buy));
        assert_eq!(decode_trade(&data(TRADE), 7).unwrap().aggressor, Some(Side::Sell));
    }

    #[test]
    fn decodes_a_depth20_frame() {
        let b = decode_depth(&data(DEPTH), 7).unwrap();
        assert_eq!(b.bids, vec![(91234.0, 1.5), (91233.5, 0.2)]);
        assert_eq!(b.asks, vec![(91234.5, 0.75), (91235.0, 3.0)]);
        assert!(!b.delayed);
        assert_eq!(b.instrument_id, 7);
    }

    /// A removed pair is unsubscribed from all three of its streams and
    /// dropped from the session's map; an added one is subscribed.
    #[tokio::test]
    async fn binance_sends_unsubscribe() {
        let mut sent: Vec<Message> = Vec::new();
        let mut subs: HashMap<String, i64> = [("BTCUSDT".to_string(), 1), ("ETHUSDT".to_string(), 2)].into_iter().collect();
        let mut req_id = 7;
        let changes = SymbolChanges {
            added: [("SOLUSDT".to_string(), (3, dataprovider::Priority::Viewed))].into_iter().collect(),
            removed: vec![2],
        };
        apply_changes(&mut sent, &mut subs, changes, &mut req_id, &mut TradeStreams::new(LiveSink::none())).await.unwrap();
        let frames: Vec<serde_json::Value> = sent
            .iter()
            .map(|m| match m {
                Message::Text(t) => serde_json::from_str(t).unwrap(),
                other => panic!("not a text frame: {other:?}"),
            })
            .collect();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["method"], "UNSUBSCRIBE");
        assert_eq!(frames[0]["params"], serde_json::json!(["ethusdt@bookTicker", "ethusdt@trade", "ethusdt@depth20@100ms"]));
        assert_eq!(frames[0]["id"], 7);
        assert_eq!(frames[1]["method"], "SUBSCRIBE");
        assert_eq!(frames[1]["params"][0], "solusdt@bookTicker");
        assert_eq!(req_id, 9);
        let want: HashMap<String, i64> = [("BTCUSDT".to_string(), 1), ("SOLUSDT".to_string(), 3)].into_iter().collect();
        assert_eq!(subs, want);
    }

    #[test]
    fn stream_name_gives_the_pair_and_kind() {
        assert_eq!(split_stream("btcusdt@depth20@100ms"), Some(("BTCUSDT".to_string(), "depth20@100ms")));
        assert_eq!(split_stream("btcusdt@trade"), Some(("BTCUSDT".to_string(), "trade")));
        assert_eq!(split_stream("nonsense"), None);
    }
}
