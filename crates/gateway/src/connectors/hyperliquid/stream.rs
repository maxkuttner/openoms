//! The Hyperliquid private stream: order updates, fills and funding of the master account.
//!
//! One WebSocket (`wss://api.hyperliquid[-testnet].xyz/ws`) needs no signing: the account
//! data is public by address. It subscribes to `orderUpdates`, `userFills` and
//! `userFundings` for the account. The server closes a connection that is silent for 60s,
//! so the stream sends `{"method":"ping"}` every 30s.
//!
//! `userFills` and `userFundings` start with a snapshot (`isSnapshot: true`) of past rows.
//! The stream drops it: on `Connected` the reconciler pulls fills and funding over REST,
//! and books each once.

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::Duration;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{info, warn};

use super::adapter::{fill, funding, order_update, HyperliquidAdapter};
use crate::stream_health::StreamHandle;
use crate::stream_supervisor::{supervise, Session, StreamResult};
use crate::venue_event::VenueEvent as VEvent;

const HEARTBEAT_SECS: u64 = 30;
const CHANNELS: [&str; 3] = ["orderUpdates", "userFills", "userFundings"];

struct HyperliquidSession {
    adapter: Arc<HyperliquidAdapter>,
    health: StreamHandle,
    tx: mpsc::Sender<VEvent>,
}

#[async_trait::async_trait]
impl Session for HyperliquidSession {
    async fn run_once(&mut self) -> StreamResult {
        let result = connect_and_run(&self.adapter, &self.health, &self.tx).await;
        let _ = self.tx.send(VEvent::Disconnected).await;
        result
    }
}

pub async fn run(environment: &'static str, adapter: Arc<HyperliquidAdapter>, health: StreamHandle, tx: mpsc::Sender<VEvent>) {
    info!(env = environment, "starting Hyperliquid private stream");
    let session = HyperliquidSession { adapter, health: health.clone(), tx };
    let name: &'static str = if environment == "LIVE" { "HYPERLIQUID/LIVE" } else { "HYPERLIQUID/PAPER" };
    supervise(name, health, session).await
}

pub(crate) fn subscribe(channel: &str, user: &str) -> serde_json::Value {
    serde_json::json!({"method": "subscribe", "subscription": {"type": channel, "user": user}})
}

/// The venue events of one pushed message. Snapshots give none.
/// One connection is one account, so ingest resolves the account from the connection.
pub(crate) fn venue_events(msg: &serde_json::Value) -> Vec<VEvent> {
    let data = &msg["data"];
    if data["isSnapshot"].as_bool() == Some(true) {
        return Vec::new();
    }
    match msg["channel"].as_str() {
        Some("orderUpdates") => data
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|u| {
                let status = u["status"].as_str().unwrap_or("");
                let ts = u["statusTimestamp"].as_i64().and_then(|ms| chrono::TimeZone::timestamp_millis_opt(&chrono::Utc, ms).single());
                let update = order_update(&u["order"], status, ts, "");
                if update.is_none() && super::adapter::is_perp(u["order"]["coin"].as_str().unwrap_or("")) {
                    warn!(status, oid = u["order"]["oid"].as_u64().unwrap_or(0), "Hyperliquid WS: order update not understood");
                }
                update.map(VEvent::Order)
            })
            .collect(),
        Some("userFills") => data["fills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| match fill(d, "") {
                Ok(f) => f.map(VEvent::Fill),
                Err(missing) => {
                    warn!(missing, "Hyperliquid WS: fill skipped");
                    None
                }
            })
            .collect(),
        Some("userFundings") => {
            let rows = data["fundings"].as_array().or_else(|| data.as_array());
            rows.into_iter().flatten().filter_map(|r| funding(r, "")).map(VEvent::Funding).collect()
        }
        _ => Vec::new(),
    }
}

async fn connect_and_run(
    adapter: &Arc<HyperliquidAdapter>,
    health: &StreamHandle,
    tx: &mpsc::Sender<VEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    health.set_heartbeat_secs(HEARTBEAT_SECS);
    let (mut ws, _) = connect_async(adapter.ws_url()).await?;
    info!("Hyperliquid private WS connected");
    for channel in CHANNELS {
        ws.send(Message::Text(subscribe(channel, adapter.account()).to_string())).await?;
    }
    let mut acked = 0;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECS));
    heartbeat.tick().await;

    loop {
        let text = tokio::select! {
            _ = heartbeat.tick() => {
                ws.send(Message::Text(r#"{"method":"ping"}"#.to_string())).await?;
                continue;
            }
            msg = ws.next() => {
                let Some(msg) = msg else { break };
                health.record_check();
                match msg? {
                    Message::Text(t) => t,
                    Message::Ping(p) => { ws.send(Message::Pong(p)).await?; continue; }
                    Message::Close(_) => break,
                    _ => continue,
                }
            }
        };
        let v: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                // The server answers some failures in plain text.
                warn!(raw = %text, "Hyperliquid WS: not JSON");
                continue;
            }
        };
        match v["channel"].as_str() {
            Some("subscriptionResponse") => {
                acked += 1;
                if acked == CHANNELS.len() {
                    info!("Hyperliquid private WS subscribed");
                    health.set_live();
                    if tx.send(VEvent::Connected).await.is_err() {
                        return Ok(());
                    }
                }
            }
            Some("error") => return Err(format!("Hyperliquid WS error: {}", v["data"]).into()),
            Some("pong") => {}
            _ => {
                let events = venue_events(&v);
                if !events.is_empty() {
                    health.record_event();
                }
                for event in events {
                    if tx.send(event).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::venue_event::VenueOrderStatus;

    #[test]
    fn subscriptions_name_the_master_account() {
        let s = subscribe("userFills", "0xabc");
        assert_eq!(s["subscription"], serde_json::json!({"type": "userFills", "user": "0xabc"}));
    }

    #[test]
    fn snapshots_are_left_to_the_reconciler() {
        let msg = serde_json::json!({"channel": "userFills", "data": {"isSnapshot": true, "user": "0xabc", "fills": [
            {"coin": "BTC", "px": "1", "sz": "1", "side": "B", "time": 1, "oid": 1, "tid": 1, "fee": "0", "feeToken": "USDC"}]}});
        assert!(venue_events(&msg).is_empty());
    }

    #[test]
    fn pushes_become_orders_fills_and_funding() {
        let order = serde_json::json!({"channel": "orderUpdates", "data": [{"order": {
            "coin": "BTC", "side": "B", "limitPx": "95000.0", "sz": "0.0", "oid": 7, "timestamp": 1765720000000_i64,
            "origSz": "0.001", "cloid": "0x3f6b1c2e8a4d4e5f9b211c2d3e4f5a6b"}, "status": "filled", "statusTimestamp": 1765720000100_i64}]});
        let VEvent::Order(o) = &venue_events(&order)[0] else { panic!() };
        assert_eq!((o.venue_order_id.as_str(), o.status.clone(), o.cum_qty, o.buy), ("7", VenueOrderStatus::Filled, 0.001, true));
        assert_eq!(o.client_order_id.as_deref(), Some("3f6b1c2e-8a4d-4e5f-9b21-1c2d3e4f5a6b"));

        let fills = serde_json::json!({"channel": "userFills", "data": {"user": "0xabc", "fills": [
            {"coin": "BTC", "px": "95000.0", "sz": "0.001", "side": "B", "time": 1765720000050_i64, "oid": 7, "tid": 99, "fee": "0.04", "feeToken": "USDC"}]}});
        let VEvent::Fill(f) = &venue_events(&fills)[0] else { panic!() };
        assert_eq!((f.exec_id.as_str(), f.fee.clone()), ("99", Some((0.04, "USDC".to_string()))));

        let fundings = serde_json::json!({"channel": "userFundings", "data": {"user": "0xabc", "fundings": [
            {"time": 1765720800000_i64, "coin": "BTC", "usdc": "-0.2", "szi": "0.001", "fundingRate": "0.0001"}]}});
        let VEvent::Funding(p) = &venue_events(&fundings)[0] else { panic!() };
        assert_eq!((p.funding_id.as_str(), p.amount), ("1765720800000-BTC", 0.2));
    }

    #[test]
    fn a_rejected_order_carries_the_venue_reason() {
        let msg = serde_json::json!({"channel": "orderUpdates", "data": [{"order": {
            "coin": "ETH", "side": "A", "limitPx": "3000", "sz": "1", "oid": 8, "timestamp": 1, "origSz": "1"},
            "status": "perpMarginRejected", "statusTimestamp": 2}]});
        let VEvent::Order(o) = &venue_events(&msg)[0] else { panic!() };
        assert_eq!(o.status, VenueOrderStatus::Rejected { reason: "perpMarginRejected".into() });
    }
}
