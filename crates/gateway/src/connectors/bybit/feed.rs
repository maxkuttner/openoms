//! The Bybit spot top-of-book feed, as a [`LiveQuoteFeed`].
//!
//! It subscribes to `orderbook.1.<PAIR>` on the v5 public spot stream. It needs no key and no signing.
//! Like the Binance feed, it supplies production prices to mark positions held on a paper venue.
//!
//! This feed prices every listing on the BYBIT venue (see `venue_source`).
//! It never marks a Binance listing, and Binance's book never prices a BYBIT listing.

use std::collections::HashMap;

use chrono::Utc;
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, LiveQuoteFeed, LiveSink, ProviderError, Quote,
    Priority, SymbolChanges,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{interval, Duration};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{info, warn};

const WS_URL: &str = "wss://stream.bybit.com/v5/public/spot";
const SOURCE_CODE: &str = "BYBIT";

/// Bybit closes a connection that is silent for 30s.
/// Its docs prescribe an application-level `{"op":"ping"}` every 20s.
/// A WebSocket ping frame does not work, because it does not reset Bybit's timer.
const PING_SECS: u64 = 20;

/// The best bid and ask, kept across messages.
///
/// `orderbook.1` is a stateful topic. A `snapshot` replaces the book.
/// A `delta` carries only the side that changed.
/// So the feed keeps the last known level per pair.
/// It emits a quote only when both sides are known, never a half-quote.
#[derive(Default, Clone, Copy)]
struct Top {
    bid: Option<(f64, f64)>,
    ask: Option<(f64, f64)>,
}

pub struct BybitFeed;

impl DataProvider for BybitFeed {
    fn code(&self) -> &'static str {
        SOURCE_CODE
    }
}

impl FeedSymbology for BybitFeed {
    /// Crypto spot pairs on the BYBIT venue.
    /// Bybit's book prices Bybit's own listings only, never another venue's pair (per-venue sources).
    fn candidates(&self) -> InstrumentFilter {
        InstrumentFilter {
            instrument_class: Some("SPOT"),
            asset_class: Some("CRYPTO"),
            venue: Some("BYBIT"),
        }
    }

    /// Returns the symbol unchanged: the master symbol is the pair and matches the `s` field exactly.
    /// A dashed symbol (`BTC-USD`, `BTC-USDT`) is a Coinbase or OKX pair, not a Bybit pair.
    /// It returns `None` for those, because an unknown topic can fail the whole subscribe request.
    fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
        (!symbol.contains('-')).then(|| symbol.to_string())
    }
}

#[async_trait::async_trait]
impl LiveQuoteFeed for BybitFeed {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        _events: &LiveSink,
    ) -> Result<(), ProviderError> {
        // This feed has no line cap, so priorities do not matter.
        let mut sym_to_id = dataprovider::symbol_ids(symbols);
        let mut books: HashMap<String, Top> = HashMap::new();

        let (mut ws, _) = connect_async(WS_URL)
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        info!(url = WS_URL, "Bybit feed: connected");

        request(&mut ws, "subscribe", sym_to_id.keys().cloned().collect()).await?;
        // Each ping gets an answer, so the answers show liveness.
        health.on_heartbeat_every(PING_SECS);
        health.on_connected();
        info!(count = sym_to_id.len(), "Bybit feed: live");

        let mut ping = interval(Duration::from_secs(PING_SECS));
        ping.tick().await; // consume the immediate first tick

        loop {
            let text = tokio::select! {
                _ = ping.tick() => {
                    ws.send(Message::Text(r#"{"op":"ping"}"#.to_string()))
                        .await
                        .map_err(|e| ProviderError::Request(e.to_string()))?;
                    continue;
                }
                changes = add_rx.recv() => {
                    match changes {
                        Some(changes) => {
                            let (gone, new) = changes.apply(&mut sym_to_id);
                            info!(added = new.len(), removed = gone.len(), "Bybit feed: changing symbols");
                            for pair in &gone {
                                books.remove(pair);
                            }
                            request(&mut ws, "unsubscribe", gone).await?;
                            request(&mut ws, "subscribe", new).await?;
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
                    warn!(error = %e, raw = %text, "Bybit feed: parse failed");
                    continue;
                }
            };

            // Subscribe acks and pongs have `op`, not `topic`.
            if v.get("topic").is_none() {
                if v["success"] == serde_json::json!(false) {
                    warn!(raw = %text, "Bybit feed: request rejected");
                }
                continue;
            }

            let data = &v["data"];
            let Some(pair) = data["s"].as_str() else { continue };
            let Some(&instrument_id) = sym_to_id.get(pair) else { continue };

            let is_snapshot = v["type"].as_str() == Some("snapshot");
            let book = books.entry(pair.to_string()).or_default();
            if is_snapshot {
                // A snapshot is the whole book.
                // A side that it lacks is gone, so do not keep the previous level.
                *book = Top::default();
            }
            if let Some(bid) = level(&data["b"]) {
                book.bid = bid;
            }
            if let Some(ask) = level(&data["a"]) {
                book.ask = ask;
            }

            let (Some((bid, bid_sz)), Some((ask, ask_sz))) = (book.bid, book.ask) else {
                continue; // only one side known so far
            };

            let quote = Quote {
                instrument_id,
                bid,
                ask,
                bid_size: bid_sz as u32,
                ask_size: ask_sz as u32,
                ts_recv: Utc::now(),
                source_code: SOURCE_CODE,
                last: None,
                delayed: false,
            };
            health.on_event();
            if out.send(quote).await.is_err() {
                warn!("Bybit feed: mark router gone, ending session");
                return Ok(());
            }
        }

        Ok(())
    }
}

/// Sends `op` (`subscribe` or `unsubscribe`) for the `orderbook.1` topic of each pair.
async fn request<S>(ws: &mut S, op: &str, pairs: Vec<String>) -> Result<(), ProviderError>
where
    S: SinkExt<Message> + Unpin,
    <S as futures_util::Sink<Message>>::Error: std::fmt::Display,
{
    if pairs.is_empty() {
        return Ok(());
    }
    let args: Vec<String> = pairs.iter().map(|p| format!("orderbook.1.{p}")).collect();
    let msg = serde_json::json!({ "op": op, "args": args });
    ws.send(Message::Text(msg.to_string()))
        .await
        .map_err(|e| ProviderError::Request(e.to_string()))
}

/// Reads one side of an `orderbook.1` update.
///
/// Returns `None` when the side is absent: the delta did not touch it, so keep the previous level.
/// Returns `Some(None)` when Bybit removed the level (size "0").
/// The caller must clear the level, so no stale price stays.
#[allow(clippy::option_option)]
fn level(side: &serde_json::Value) -> Option<Option<(f64, f64)>> {
    let arr = side.as_array()?;
    let first = arr.first()?;
    let price: f64 = first.get(0)?.as_str()?.parse().ok()?;
    let size: f64 = first.get(1)?.as_str()?.parse().ok()?;
    Some(if size == 0.0 { None } else { Some((price, size)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Coinbase products (`BTC-USD`) are crypto spot too, but they are not Bybit symbols.
    // An unknown topic can fail Bybit's whole subscribe request.
    #[test]
    fn bybit_skips_dashed_symbols() {
        assert_eq!(BybitFeed.to_feed_symbol("BTC-USD"), None);
        assert_eq!(BybitFeed.to_feed_symbol("BTCUSDT").as_deref(), Some("BTCUSDT"));
    }

    #[test]
    fn bybit_prices_only_bybit_listings() {
        assert_eq!(BybitFeed.candidates().venue, Some("BYBIT"));
    }

    fn json(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn reads_a_level() {
        let v = json(r#"{"b":[["74.72","138.8075"]]}"#);
        assert_eq!(level(&v["b"]), Some(Some((74.72, 138.8075))));
    }

    #[test]
    fn absent_side_leaves_previous_level_alone() {
        // A delta that did not touch this side. [] means "no change", not "no bid".
        let v = json(r#"{"b":[]}"#);
        assert_eq!(level(&v["b"]), None);
    }

    #[test]
    fn zero_size_clears_the_level() {
        // Bybit deletes a level by sending size "0".
        // Keeping the old price would leave a stale bid after Bybit pulled it.
        let v = json(r#"{"b":[["74.72","0"]]}"#);
        assert_eq!(level(&v["b"]), Some(None));
    }

    #[test]
    fn decodes_a_real_snapshot_frame() {
        let raw = r#"{"topic":"orderbook.1.SOLUSDT","ts":1784287273269,"type":"snapshot","data":{"s":"SOLUSDT","b":[["74.72","138.8075"]],"a":[["74.73","16.3301"]],"u":8666785,"seq":155684298279}}"#;
        let v = json(raw);
        assert_eq!(v["data"]["s"].as_str(), Some("SOLUSDT"));
        assert_eq!(v["type"].as_str(), Some("snapshot"));
        assert_eq!(level(&v["data"]["b"]), Some(Some((74.72, 138.8075))));
        assert_eq!(level(&v["data"]["a"]), Some(Some((74.73, 16.3301))));
    }
}
