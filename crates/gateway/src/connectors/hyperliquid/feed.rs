//! The Hyperliquid top-of-book feed: the public `bbo` channel of each perpetual, from
//! mainnet (prices mark testnet positions too, as the other crypto feeds do). No key.
//!
//! It prices the HYPERLIQUID venue's perpetuals only; the master symbol `BTC-PERP` is the coin `BTC`.

use std::collections::HashMap;

use chrono::Utc;
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, LiveQuoteFeed, LiveSink, Priority, ProviderError, Quote,
    SymbolChanges,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{interval, Duration};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{info, warn};

use super::adapter::{coin_of, num, VENUE};

const WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
/// The server closes a connection silent for 60s; a quiet coin's bbo may not change for that long.
const PING_SECS: u64 = 30;

pub struct HyperliquidFeed;

impl DataProvider for HyperliquidFeed {
    fn code(&self) -> &'static str {
        VENUE
    }
}

impl FeedSymbology for HyperliquidFeed {
    fn candidates(&self) -> InstrumentFilter {
        InstrumentFilter { instrument_class: Some("PERPETUAL"), asset_class: Some("CRYPTO"), venue: Some(VENUE) }
    }

    fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
        coin_of(symbol).map(str::to_string)
    }
}

/// A price and its size.
type Level = (f64, f64);

/// The best bid and ask of a `bbo` push: `{coin, time, bbo: [bid | null, ask | null]}`.
pub(crate) fn top(data: &serde_json::Value) -> Option<(&str, Level, Level)> {
    let level = |l: &serde_json::Value| Some((num(&l["px"])?, num(&l["sz"])?));
    Some((data["coin"].as_str()?, level(&data["bbo"][0])?, level(&data["bbo"][1])?))
}

fn subscription(method: &str, coin: &str) -> String {
    serde_json::json!({"method": method, "subscription": {"type": "bbo", "coin": coin}}).to_string()
}

#[async_trait::async_trait]
impl LiveQuoteFeed for HyperliquidFeed {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        _events: &LiveSink,
    ) -> Result<(), ProviderError> {
        let mut sym_to_id = dataprovider::symbol_ids(symbols);
        let (mut ws, _) = connect_async(WS_URL).await.map_err(|e| ProviderError::Request(e.to_string()))?;
        info!(url = WS_URL, "Hyperliquid feed: connected");
        let send = |m: String| Message::Text(m);
        for coin in sym_to_id.keys() {
            ws.send(send(subscription("subscribe", coin))).await.map_err(|e| ProviderError::Request(e.to_string()))?;
        }
        health.on_heartbeat_every(PING_SECS);
        health.on_connected();
        info!(count = sym_to_id.len(), "Hyperliquid feed: live");

        let mut ping = interval(Duration::from_secs(PING_SECS));
        ping.tick().await;
        loop {
            let text = tokio::select! {
                _ = ping.tick() => {
                    ws.send(send(r#"{"method":"ping"}"#.to_string())).await.map_err(|e| ProviderError::Request(e.to_string()))?;
                    continue;
                }
                changes = add_rx.recv() => {
                    match changes {
                        Some(changes) => {
                            let (gone, new) = changes.apply(&mut sym_to_id);
                            info!(added = new.len(), removed = gone.len(), "Hyperliquid feed: changing symbols");
                            for coin in &gone {
                                ws.send(send(subscription("unsubscribe", coin))).await.map_err(|e| ProviderError::Request(e.to_string()))?;
                            }
                            for coin in &new {
                                ws.send(send(subscription("subscribe", coin))).await.map_err(|e| ProviderError::Request(e.to_string()))?;
                            }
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
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                warn!(raw = %text, "Hyperliquid feed: not JSON");
                continue;
            };
            if v["channel"].as_str() != Some("bbo") {
                continue;
            }
            let Some((coin, (bid, bid_sz), (ask, ask_sz))) = top(&v["data"]) else { continue };
            let Some(&instrument_id) = sym_to_id.get(coin) else { continue };
            health.on_event();
            let quote = Quote {
                instrument_id,
                bid,
                ask,
                bid_size: bid_sz as u32,
                ask_size: ask_sz as u32,
                ts_recv: Utc::now(),
                source_code: VENUE,
                last: None,
                delayed: false,
            };
            if out.send(quote).await.is_err() {
                warn!("Hyperliquid feed: mark router gone, ending session");
                return Ok(());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_prices_hyperliquid_perpetuals_by_coin() {
        assert_eq!(HyperliquidFeed.to_feed_symbol("BTC-PERP").as_deref(), Some("BTC"));
        assert_eq!(HyperliquidFeed.to_feed_symbol("BTCUSDT"), None);
        assert_eq!(HyperliquidFeed.candidates().venue, Some(VENUE));
        assert_eq!(HyperliquidFeed.candidates().instrument_class, Some("PERPETUAL"));
    }

    #[test]
    fn a_bbo_push_needs_both_sides() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"coin":"BTC","time":1765720000000,"bbo":[{"px":"95000.0","sz":"1.5","n":3},{"px":"95001.0","sz":"0.2","n":1}]}"#,
        )
        .unwrap();
        assert_eq!(top(&v), Some(("BTC", (95000.0, 1.5), (95001.0, 0.2))));
        let half: serde_json::Value = serde_json::from_str(r#"{"coin":"BTC","time":1,"bbo":[null,{"px":"1","sz":"1","n":1}]}"#).unwrap();
        assert_eq!(top(&half), None);
    }
}
