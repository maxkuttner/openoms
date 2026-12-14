//! The Hyperliquid perpetuals connector: `HyperliquidAdapter` and `HyperliquidCloses`.
//!
//! Hyperliquid has two endpoints. `POST /info` takes unsigned queries, always about the
//! master account's address (an API wallet's own address has no data). `POST /exchange`
//! takes signed actions (see `sign.rs`); the API wallet ("agent") signs them for the master
//! account. Nonces are millisecond timestamps, unique per signer.
//!
//! Symbol mapping: one perpetual per coin of the first perp dex's `meta.universe`. The
//! master symbol is `<COIN>-PERP` on venue `HYPERLIQUID`, settled in USDC. The coin (for
//! example `BTC`) is the routing symbol and the native id. The venue's asset id is the
//! coin's index in the universe. Spot pairs (`@107`, `PURR/USDC`) and HIP-3 dexes
//! (`xyz:XYZ100`) are not listed and their rows are skipped.
//!
//! Prices take at most 5 significant figures and at most `6 - szDecimals` decimals (an
//! integer price always goes); sizes take `szDecimals` decimals.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use dataprovider::{DerivativeDef, InstrumentDef};
use k256::ecdsa::SigningKey;
use reqwest::Client;
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::sign::{self, float_to_wire, Msg};
use crate::adapter::{BrokerAdapter, BrokerError, BrokerInstrument, BrokerOrderRequest, BrokerOrderResponse, InstrumentProvider};
use crate::contract::{BrokerOpenOrder, BrokerOrderOutcome, BrokerOrderState};
use crate::margin::{Leverage, MarginMode, OrderCapacity, PositionMargin, VenueMargin};
use crate::venue_event::{Cursor, ExecutionSource, PullHints, PullPage, VenueFill, VenueFunding, VenueOrderStatus, VenueOrderUpdate};

pub const VENUE: &str = "HYPERLIQUID";
const MAINNET_URL: &str = "https://api.hyperliquid.xyz";
const TESTNET_URL: &str = "https://api.hyperliquid-testnet.xyz";
/// A market order is an IOC limit this far through the mid, as the venue's own SDK does.
const MARKET_SLIPPAGE: f64 = 0.05;
/// The venue's smallest order value, in USDC.
const MIN_NOTIONAL: f64 = 10.0;
/// `userFillsByTime` answers at most this many rows; a full page means more.
const FILLS_PAGE: usize = 2000;
/// `userFunding` answers at most this many rows.
const FUNDING_PAGE: usize = 500;
/// Where a finished fill pull resumes: this far before its newest fill, so a fill
/// indexed late is still read. Re-reads are trade-id duplicates.
const LATE_MARGIN_MS: i64 = 600_000;
/// How long the coin list is kept before it is read again.
const META_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// The OMS stores it as `{"kind":"Hyperliquid", …}`.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct HyperliquidCredentials {
    /// The master account's 0x address: the account the orders trade for.
    pub account_address: String,
    /// The API wallet's private key (approved for the account at app.hyperliquid.xyz/API).
    pub agent_private_key: String,
}

impl HyperliquidCredentials {
    pub const KIND: &'static str = "Hyperliquid";
}

/// The perpetuals of the universe, by coin.
pub(crate) type Assets = Arc<HashMap<String, Asset>>;

/// One perpetual of the universe.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Asset {
    pub index: u64,
    pub sz_decimals: u32,
}

pub struct HyperliquidAdapter {
    client: Client,
    base_url: &'static str,
    ws_url: &'static str,
    mainnet: bool,
    account: String,
    key: Option<SigningKey>,
    meta: Mutex<Option<(std::time::Instant, Assets)>>,
    last_nonce: AtomicU64,
}

impl HyperliquidAdapter {
    /// An adapter for `account` signing with `agent_key`. Without a key it can read but not trade
    /// (the universe load needs no key).
    pub fn new(account: &str, agent_key: Option<&str>, environment: &str) -> Result<Self, String> {
        let mainnet = environment == "LIVE";
        let (base_url, ws_url) = if mainnet {
            (MAINNET_URL, "wss://api.hyperliquid.xyz/ws")
        } else {
            (TESTNET_URL, "wss://api.hyperliquid-testnet.xyz/ws")
        };
        let account = account.trim().to_lowercase();
        if !account.is_empty() && !is_address(&account) {
            return Err("the account address must be 0x followed by 40 hex digits".into());
        }
        let key = agent_key.filter(|k| !k.trim().is_empty()).map(sign::parse_key).transpose()?;
        let client = Client::builder().timeout(std::time::Duration::from_secs(10)).build().unwrap_or_default();
        Ok(Self { client, base_url, ws_url, mainnet, account, key, meta: Mutex::new(None), last_nonce: AtomicU64::new(0) })
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn ws_url(&self) -> &'static str {
        self.ws_url
    }

    /// The API wallet's address, for the credentials check.
    pub fn agent_address(&self) -> Option<String> {
        self.key.as_ref().map(sign::address)
    }

    /// A nonce above every earlier one of this adapter: the time in ms, or one more than the last.
    fn nonce(&self) -> u64 {
        let now = Utc::now().timestamp_millis() as u64;
        let mut last = self.last_nonce.load(Ordering::Relaxed);
        loop {
            let next = now.max(last + 1);
            match self.last_nonce.compare_exchange(last, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return next,
                Err(seen) => last = seen,
            }
        }
    }

    pub async fn info(&self, body: serde_json::Value) -> Result<serde_json::Value, BrokerError> {
        let resp = self.client.post(format!("{}/info", self.base_url)).json(&body).send().await;
        read(resp).await
    }

    /// Signs and sends one action. Returns the `response` of an `ok` answer.
    async fn exchange(&self, action: Msg) -> Result<serde_json::Value, BrokerError> {
        let key = self.key.as_ref().ok_or_else(|| BrokerError::NotConfigured("no API wallet key".into()))?;
        let nonce = self.nonce();
        let signature = sign::sign_action(key, &action, nonce, None, self.mainnet);
        let body = serde_json::json!({
            "action": action.to_json(),
            "nonce": nonce,
            "signature": signature.to_json(),
            "vaultAddress": null,
        });
        let resp = self.client.post(format!("{}/exchange", self.base_url)).json(&body).send().await;
        exchange_answer(read(resp).await?)
    }

    /// The perpetuals of the first perp dex, by coin. Kept for ten minutes.
    pub(crate) async fn assets(&self) -> Result<Assets, BrokerError> {
        let mut cached = self.meta.lock().await;
        if let Some((at, assets)) = cached.as_ref() {
            if at.elapsed() < META_TTL {
                return Ok(assets.clone());
            }
        }
        let meta = self.info(serde_json::json!({"type": "meta"})).await?;
        let assets = Arc::new(parse_assets(&meta));
        *cached = Some((std::time::Instant::now(), assets.clone()));
        Ok(assets)
    }

    async fn asset(&self, coin: &str) -> Result<Asset, BrokerError> {
        self.assets()
            .await?
            .get(coin)
            .copied()
            .ok_or_else(|| BrokerError::BrokerRejected(format!("Hyperliquid lists no perpetual {coin}")))
    }

    async fn mid(&self, coin: &str) -> Result<f64, BrokerError> {
        let mids = self.info(serde_json::json!({"type": "allMids"})).await?;
        num(&mids[coin]).ok_or_else(|| BrokerError::BrokerRejected(format!("Hyperliquid has no mid price for {coin}")))
    }

    /// The credentials check: the key must be the account's own or an API wallet approved for it.
    pub async fn check_credentials(&self) -> Result<(), String> {
        let agent = self.agent_address().ok_or("no API wallet key")?;
        if agent == self.account {
            return Ok(());
        }
        let role = self.info(serde_json::json!({"type": "userRole", "user": agent})).await.map_err(|e| e.to_string())?;
        match (role["role"].as_str(), role["data"]["user"].as_str()) {
            (Some("agent"), Some(user)) if user.eq_ignore_ascii_case(&self.account) => Ok(()),
            (Some("agent"), Some(user)) => Err(format!("the API wallet {agent} is approved for {user}, not for {}", self.account)),
            _ => Err(format!("the API wallet {agent} is not approved for any account; approve it at app.hyperliquid.xyz/API")),
        }
    }

    async fn order_rows(&self) -> Result<Vec<serde_json::Value>, BrokerError> {
        let rows = self.info(serde_json::json!({"type": "frontendOpenOrders", "user": self.account})).await?;
        Ok(rows.as_array().cloned().unwrap_or_default().into_iter().filter(|o| is_perp(o["coin"].as_str().unwrap_or(""))).collect())
    }
}

fn is_address(s: &str) -> bool {
    s.len() == 42 && s.starts_with("0x") && s[2..].chars().all(|c| c.is_ascii_hexdigit())
}

/// A coin of the first perp dex: not a spot pair (`@107`, `PURR/USDC`), not a HIP-3 dex (`xyz:ABC`).
pub(crate) fn is_perp(coin: &str) -> bool {
    !coin.is_empty() && !coin.starts_with('@') && !coin.contains('/') && !coin.contains(':')
}

async fn read(resp: Result<reqwest::Response, reqwest::Error>) -> Result<serde_json::Value, BrokerError> {
    let resp = resp.map_err(|e| BrokerError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| BrokerError::Network(e.to_string()))?;
    if status == 429 || status >= 500 {
        return Err(crate::adapter::http_failure(status, text));
    }
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) if status < 400 => Ok(v),
        // A 4xx with a body is the venue refusing the request.
        Ok(_) | Err(_) if status >= 400 => Err(BrokerError::BrokerRejected(format!("HTTP {status}: {text}"))),
        _ => Err(BrokerError::Network(format!("HTTP {status}: {text}"))),
    }
}

/// `{"status":"ok","response":{..}}` gives the response; `{"status":"err","response":"why"}` is a rejection.
pub(crate) fn exchange_answer(v: serde_json::Value) -> Result<serde_json::Value, BrokerError> {
    match v["status"].as_str() {
        Some("ok") => Ok(v["response"].clone()),
        Some("err") => Err(BrokerError::BrokerRejected(v["response"].as_str().map(str::to_string).unwrap_or_else(|| v["response"].to_string()))),
        _ => Err(BrokerError::Network(format!("unexpected Hyperliquid answer: {v}"))),
    }
}

/// The first status of an order answer: the venue order id, or the rejection.
/// An accepted order without an id leaves its outcome unknown, so it is `Network`.
pub(crate) fn placed(response: &serde_json::Value) -> Result<BrokerOrderResponse, BrokerError> {
    let status = &response["data"]["statuses"][0];
    if let Some(e) = status["error"].as_str() {
        return Err(BrokerError::BrokerRejected(e.to_string()));
    }
    let oid = status["resting"]["oid"].as_u64().or_else(|| status["filled"]["oid"].as_u64());
    match oid {
        Some(oid) => Ok(BrokerOrderResponse { external_order_id: oid.to_string() }),
        None => Err(BrokerError::Network(format!("Hyperliquid accepted the order but returned no oid: {response}"))),
    }
}

/// Reads a decimal string (the venue pads some with a space) or a number.
pub(crate) fn num(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::String(s) => s.trim().parse().ok(),
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn time_ms(v: &serde_json::Value) -> Option<DateTime<Utc>> {
    v.as_i64().and_then(|ms| Utc.timestamp_millis_opt(ms).single())
}

pub(crate) fn parse_assets(meta: &serde_json::Value) -> HashMap<String, Asset> {
    meta["universe"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, a)| {
            Some((a["name"].as_str()?.to_string(), Asset { index: i as u64, sz_decimals: a["szDecimals"].as_u64()? as u32 }))
        })
        .collect()
}

/// The master symbol of a coin's perpetual, and back.
pub fn master_symbol(coin: &str) -> String {
    format!("{coin}-PERP")
}

pub fn coin_of(symbol: &str) -> Option<&str> {
    symbol.strip_suffix("-PERP").filter(|c| !c.is_empty())
}

fn price_decimals(sz_decimals: u32) -> i32 {
    6 - sz_decimals as i32
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Round {
    Nearest,
    Down,
    Up,
}

/// A price the venue takes: an integer as is, else at most 5 significant figures and
/// `6 - szDecimals` decimals, rounded as asked.
pub(crate) fn venue_price(px: f64, sz_decimals: u32, round: Round) -> f64 {
    if (px - px.round()).abs() < 1e-9 {
        return px.round();
    }
    // Significant figures count from the first non-zero digit.
    let int_digits = px.abs().log10().floor() as i32 + 1;
    let decimals = price_decimals(sz_decimals).min(5 - int_digits).max(0);
    let scale = 10f64.powi(decimals);
    let v = px * scale;
    let r = match round {
        Round::Nearest => v.round(),
        Round::Down => (v + 1e-9).floor(),
        Round::Up => (v - 1e-9).ceil(),
    };
    r / scale
}

pub(crate) fn venue_size(qty: f64, sz_decimals: u32) -> f64 {
    let scale = 10f64.powi(sz_decimals as i32);
    (qty * scale).round() / scale
}

/// The limit of a market order: the mid moved by the slippage, through the book.
pub(crate) fn market_price(mid: f64, buy: bool, sz_decimals: u32) -> f64 {
    let px = if buy { mid * (1.0 + MARKET_SLIPPAGE) } else { mid * (1.0 - MARKET_SLIPPAGE) };
    venue_price(px, sz_decimals, Round::Nearest)
}

/// Our order UUID as a venue client order id: 0x and its 32 hex digits.
pub(crate) fn cloid(order_id: &str) -> Option<String> {
    uuid::Uuid::parse_str(order_id).ok().map(|u| format!("0x{}", u.simple()))
}

/// A venue client order id back as our UUID; another client's id stays as it is.
pub(crate) fn client_id(v: &serde_json::Value) -> Option<String> {
    let c = v.as_str().filter(|c| !c.is_empty())?;
    Some(match uuid::Uuid::parse_str(c.trim_start_matches("0x")) {
        Ok(u) => u.to_string(),
        Err(_) => c.to_string(),
    })
}

/// The `order` action for an OMS order, given the coin's asset and, for a market order, its mid.
/// Field order matters: the venue hashes the msgpack bytes.
pub(crate) fn order_action(req: &BrokerOrderRequest, asset: Asset, mid: Option<f64>) -> Result<Msg, BrokerError> {
    let buy = !req.side.eq_ignore_ascii_case("sell");
    let size = venue_size(req.quantity, asset.sz_decimals);
    if size <= 0.0 {
        return Err(BrokerError::BrokerRejected(format!(
            "quantity {} rounds to 0 at Hyperliquid's {} size decimals",
            req.quantity, asset.sz_decimals
        )));
    }
    let passive = if buy { Round::Down } else { Round::Up };
    let limit = |tif: &str| Msg::Map(vec![("limit", Msg::Map(vec![("tif", Msg::str(tif))]))]);
    let trigger = |is_market: bool, trigger_px: f64| {
        Msg::Map(vec![(
            "trigger",
            Msg::Map(vec![
                ("isMarket", Msg::Bool(is_market)),
                ("triggerPx", Msg::str(float_to_wire(venue_price(trigger_px, asset.sz_decimals, Round::Nearest)))),
                ("tpsl", Msg::str("sl")),
            ]),
        )])
    };
    let need = |v: Option<f64>, what: &str| v.ok_or_else(|| BrokerError::BrokerRejected(format!("{} order missing {what}", req.order_type)));
    if req.post_only && req.order_type != "limit" {
        return Err(BrokerError::BrokerRejected("post-only applies to limit orders only".into()));
    }
    let (px, kind) = match req.order_type.as_str() {
        "market" => {
            let mid = need(mid, "a mid price")?;
            (market_price(mid, buy, asset.sz_decimals), limit("Ioc"))
        }
        "limit" => {
            let tif = match req.time_in_force.to_lowercase().as_str() {
                "ioc" if req.post_only => return Err(BrokerError::BrokerRejected("a post-only order rests on the book; use GTC".into())),
                "fok" if req.post_only => return Err(BrokerError::BrokerRejected("a post-only order rests on the book; use GTC".into())),
                // Add-liquidity-only: the venue cancels the order rather than let it cross.
                _ if req.post_only => "Alo",
                "ioc" => "Ioc",
                "fok" => return Err(BrokerError::BrokerRejected("Hyperliquid has no fill-or-kill; use IOC".into())),
                // Day has no meaning on a 24/7 venue.
                _ => "Gtc",
            };
            (venue_price(need(req.limit_price, "limit_price")?, asset.sz_decimals, passive), limit(tif))
        }
        "stop" => {
            let stop = need(req.stop_price, "stop_price")?;
            (market_price(stop, buy, asset.sz_decimals), trigger(true, stop))
        }
        "stop_limit" => {
            let stop = need(req.stop_price, "stop_price")?;
            (venue_price(need(req.limit_price, "limit_price")?, asset.sz_decimals, passive), trigger(false, stop))
        }
        other => return Err(BrokerError::NotConfigured(format!("unsupported order type: {other}"))),
    };
    let mut order = vec![
        ("a", Msg::UInt(asset.index)),
        ("b", Msg::Bool(buy)),
        ("p", Msg::str(float_to_wire(px))),
        ("s", Msg::str(float_to_wire(size))),
        ("r", Msg::Bool(req.reduce_only)),
        ("t", kind),
    ];
    if let Some(c) = cloid(&req.order_id) {
        order.push(("c", Msg::str(c)));
    }
    Ok(Msg::Map(vec![
        ("type", Msg::str("order")),
        ("orders", Msg::Array(vec![Msg::Map(order)])),
        ("grouping", Msg::str("na")),
    ]))
}

pub(crate) fn cancel_action(asset: Asset, oid: u64) -> Msg {
    Msg::Map(vec![
        ("type", Msg::str("cancel")),
        ("cancels", Msg::Array(vec![Msg::Map(vec![("a", Msg::UInt(asset.index)), ("o", Msg::UInt(oid))])])),
    ])
}

/// The venue's order status names, as a recon outcome.
pub(crate) fn outcome(status: &str) -> BrokerOrderOutcome {
    match status {
        "filled" => BrokerOrderOutcome::Filled,
        "open" | "triggered" => BrokerOrderOutcome::Working,
        s if s.ends_with("Rejected") || s == "rejected" => BrokerOrderOutcome::Rejected,
        _ => BrokerOrderOutcome::Canceled,
    }
}

pub(crate) fn venue_status(status: &str) -> Option<VenueOrderStatus> {
    Some(match status {
        "open" | "triggered" => VenueOrderStatus::Working,
        "filled" => VenueOrderStatus::Filled,
        s if s.ends_with("Rejected") || s == "rejected" => VenueOrderStatus::Rejected { reason: s.to_string() },
        s if s.ends_with("Canceled") || s.ends_with("Cancel") || s == "canceled" => VenueOrderStatus::Canceled,
        _ => return None,
    })
}

fn filled_qty(o: &serde_json::Value) -> f64 {
    (num(&o["origSz"]).unwrap_or(0.0) - num(&o["sz"]).unwrap_or(0.0)).max(0.0)
}

/// The OMS name of the venue's order type ("Limit", "Market", "Stop Market", "Stop Limit", ...).
fn order_type_name(o: &serde_json::Value) -> String {
    match o["orderType"].as_str().unwrap_or("Limit") {
        "Market" => "market",
        "Stop Market" | "Take Profit Market" => "stop",
        "Stop Limit" | "Take Profit Limit" => "stop_limit",
        _ => "limit",
    }
    .to_string()
}

/// One order row (an `orderUpdates` push's `order`, or a `frontendOpenOrders` row) with its status.
pub(crate) fn order_update(o: &serde_json::Value, status: &str, ts: Option<DateTime<Utc>>, account_ref: &str) -> Option<VenueOrderUpdate> {
    let coin = o["coin"].as_str().filter(|c| is_perp(c))?;
    let order_type = if o.get("orderType").is_some() { order_type_name(o) } else { "limit".to_string() };
    Some(VenueOrderUpdate {
        venue_order_id: o["oid"].as_u64()?.to_string(),
        parent_venue_order_id: None,
        client_order_id: client_id(&o["cloid"]),
        account_ref: account_ref.to_string(),
        symbol: coin.to_string(),
        buy: o["side"].as_str() == Some("B"),
        limit_px: if order_type == "market" || order_type == "stop" { None } else { num(&o["limitPx"]) },
        stop_px: if o["isTrigger"].as_bool() == Some(true) { num(&o["triggerPx"]) } else { None },
        order_type,
        qty: num(&o["origSz"]).unwrap_or(0.0),
        status: venue_status(status)?,
        cum_qty: filled_qty(o),
        ts,
        created_at: time_ms(&o["timestamp"]),
    })
}

/// One fill row (`userFills` push or `userFillsByTime`). Trade id `tid` is the exec id.
/// `Ok(None)` for a spot or HIP-3 row; `Err` names a missing field.
pub(crate) fn fill(d: &serde_json::Value, account_ref: &str) -> Result<Option<VenueFill>, &'static str> {
    let coin = d["coin"].as_str().ok_or("coin")?;
    if !is_perp(coin) {
        return Ok(None);
    }
    let tid = d["tid"].as_u64().ok_or("tid")?;
    let fee = num(&d["fee"]).filter(|f| *f != 0.0).map(|f| (f, d["feeToken"].as_str().unwrap_or("USDC").trim().to_string()));
    Ok(Some(VenueFill {
        exec_id: tid.to_string(),
        venue_order_id: d["oid"].as_u64().ok_or("oid")?.to_string(),
        client_order_id: client_id(&d["cloid"]),
        account_ref: account_ref.to_string(),
        symbol: coin.to_string(),
        buy: match d["side"].as_str() {
            Some("B") => true,
            Some("A") => false,
            _ => return Err("side"),
        },
        qty: num(&d["sz"]).ok_or("sz")?,
        price: num(&d["px"]).ok_or("px")?,
        fee,
        executed_at: time_ms(&d["time"]),
    }))
}

/// One funding row: `{time, coin, usdc, szi, fundingRate}` (the push) or the same under `delta` (`userFunding`).
/// The venue's `usdc` is what the account received, so the OMS amount (paid) is its negative.
pub(crate) fn funding(row: &serde_json::Value, account_ref: &str) -> Option<VenueFunding> {
    let d = if row.get("delta").is_some() { &row["delta"] } else { row };
    if d.get("type").is_some_and(|t| t != "funding") {
        return None;
    }
    let coin = d["coin"].as_str().filter(|c| is_perp(c))?;
    let time = row["time"].as_i64().or_else(|| d["time"].as_i64())?;
    Some(VenueFunding {
        funding_id: format!("{time}-{coin}"),
        account_ref: account_ref.to_string(),
        symbol: coin.to_string(),
        amount: -num(&d["usdc"])?,
        currency: "USDC".into(),
        rate: num(&d["fundingRate"]),
        position_qty: num(&d["szi"]),
        paid_at: Utc.timestamp_millis_opt(time).single()?,
    })
}

/// One page of `userFillsByTime` from `start_ms`. A full page continues from its newest
/// fill (inclusive, so duplicates are skipped by trade id); the last page resumes a margin before it.
pub(crate) fn fills_page(rows: &serde_json::Value, account_ref: &str, start_ms: i64) -> PullPage {
    let rows = rows.as_array().cloned().unwrap_or_default();
    let mut fills = Vec::new();
    for d in &rows {
        match fill(d, account_ref) {
            Ok(Some(f)) => fills.push(f),
            Ok(None) => {}
            Err(missing) => warn!(tid = d["tid"].as_u64().unwrap_or(0), missing, "Hyperliquid fills: row skipped"),
        }
    }
    let newest = rows.iter().filter_map(|d| d["time"].as_i64()).max();
    let (next, more) = match newest {
        Some(t) if rows.len() >= FILLS_PAGE && t > start_ms => (Cursor(t.to_string()), true),
        Some(t) => (Cursor((t - LATE_MARGIN_MS).max(start_ms).to_string()), false),
        None => (Cursor(String::new()), false),
    };
    PullPage { fills, next, more }
}

pub(crate) fn instruments(meta: &serde_json::Value) -> Vec<BrokerInstrument> {
    meta["universe"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let coin = a["name"].as_str()?.to_string();
            let sz_decimals = a["szDecimals"].as_u64()? as i32;
            let price_decimals = (6 - sz_decimals).max(0);
            let definition = InstrumentDef {
                symbol: master_symbol(&coin),
                venue: VENUE.to_string(),
                currency: "USDC".to_string(),
                asset_class: "CRYPTO".to_string(),
                instrument_class: "PERPETUAL".to_string(),
                name: Some(format!("{coin} perpetual")),
                price_precision: price_decimals,
                price_increment: 10f64.powi(-price_decimals),
                size_increment: 10f64.powi(-sz_decimals),
                lot_size: None,
                contract_size: 1.0,
                native_id: Some(coin.clone()),
                provider_exchange: Some(VENUE.to_string()),
                derivative: Some(DerivativeDef {
                    underlying_symbol: coin.clone(),
                    option_kind: None,
                    strike_price: None,
                    expiry_date: None,
                    expires_at: None,
                    activation_date: None,
                }),
            };
            Some(BrokerInstrument {
                broker_symbol: coin,
                broker_exchange: Some(VENUE.to_string()),
                is_tradeable: a["isDelisted"].as_bool() != Some(true),
                min_quantity: Some(10f64.powi(-sz_decimals)),
                max_quantity: None,
                min_notional: Some(MIN_NOTIONAL),
                max_notional: None,
                definition,
            })
        })
        .collect()
}
fn leverage(v: &serde_json::Value) -> Option<Leverage> {
    let mode = match v["type"].as_str()? {
        "isolated" => MarginMode::Isolated,
        _ => MarginMode::Cross,
    };
    Some(Leverage { value: v["value"].as_f64()?, mode })
}

/// The account's margin from a `clearinghouseState` answer.
pub(crate) fn margin(state: &serde_json::Value) -> Option<VenueMargin> {
    let summary = &state["marginSummary"];
    let positions = state["assetPositions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let p = &p["position"];
            Some(PositionMargin {
                symbol: p["coin"].as_str()?.to_string(),
                quantity: num(&p["szi"])?,
                entry_price: num(&p["entryPx"]),
                leverage: leverage(&p["leverage"])?,
                liquidation_price: num(&p["liquidationPx"]),
                margin_used: num(&p["marginUsed"]).unwrap_or(0.0),
                unrealized_pnl: num(&p["unrealizedPnl"]).unwrap_or(0.0),
            })
        })
        .collect();
    Some(VenueMargin {
        currency: "USDC".into(),
        account_value: num(&summary["accountValue"])?,
        margin_used: num(&summary["totalMarginUsed"]).unwrap_or(0.0),
        maintenance_margin: num(&state["crossMaintenanceMarginUsed"]).unwrap_or(0.0),
        available: num(&state["withdrawable"]).unwrap_or(0.0),
        position_notional: num(&summary["totalNtlPos"]).unwrap_or(0.0),
        positions,
    })
}

/// What one coin can be traded for, from an `activeAssetData` answer.
/// `maxTradeSzs` is [buy, sell] in coin units, at the coin's leverage and the account's free margin.
pub(crate) fn capacity(data: &serde_json::Value) -> Option<OrderCapacity> {
    let sizes = data["maxTradeSzs"].as_array()?;
    Some(OrderCapacity {
        symbol: data["coin"].as_str()?.to_string(),
        leverage: leverage(&data["leverage"])?,
        max_buy: num(sizes.first()?)?,
        max_sell: num(sizes.get(1)?)?,
        mark_price: num(&data["markPx"]),
    })
}

#[async_trait::async_trait]
impl BrokerAdapter for HyperliquidAdapter {
    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        crate::adapter::refuse_legs(req, VENUE)?;
        let asset = self.asset(&req.symbol).await?;
        let mid = if req.order_type == "market" { Some(self.mid(&req.symbol).await?) } else { None };
        let action = order_action(req, asset, mid)?;
        info!(symbol = %req.symbol, side = %req.side, "submitting order to Hyperliquid");
        placed(&self.exchange(action).await?)
    }

    async fn margin(&self, _account_ref: &str) -> Result<Option<VenueMargin>, BrokerError> {
        let state = self.info(serde_json::json!({"type": "clearinghouseState", "user": self.account})).await?;
        margin(&state).map(Some).ok_or_else(|| BrokerError::BrokerRejected("Hyperliquid sent no margin summary".into()))
    }

    async fn order_capacity(&self, _account_ref: &str, symbol: &str) -> Result<Option<OrderCapacity>, BrokerError> {
        let data = self.info(serde_json::json!({"type": "activeAssetData", "user": self.account, "coin": symbol})).await?;
        capacity(&data).map(Some).ok_or_else(|| BrokerError::BrokerRejected(format!("Hyperliquid sent no trade sizes for {symbol}")))
    }

    async fn cancel_order(&self, external_order_id: &str, symbol: &str) -> Result<(), BrokerError> {
        let oid: u64 = external_order_id
            .parse()
            .map_err(|_| BrokerError::NoSuchOrder(format!("{external_order_id} is not a Hyperliquid order id")))?;
        let asset = self.asset(symbol).await?;
        let response = self.exchange(cancel_action(asset, oid)).await?;
        match response["data"]["statuses"][0]["error"].as_str() {
            Some(e) => Err(BrokerError::BrokerRejected(e.to_string())),
            None => Ok(()),
        }
    }

    async fn open_orders(&self) -> Result<Vec<BrokerOpenOrder>, BrokerError> {
        Ok(self
            .order_rows()
            .await?
            .iter()
            .filter_map(|o| {
                Some(BrokerOpenOrder {
                    client_order_id: client_id(&o["cloid"])?,
                    venue_order_id: o["oid"].as_u64()?.to_string(),
                    symbol: o["coin"].as_str()?.to_string(),
                    executed_qty: filled_qty(o),
                })
            })
            .collect())
    }

    async fn order_status(&self, client_order_id: &str, external_order_id: &str, _symbol: &str) -> Result<BrokerOrderState, BrokerError> {
        let oid = match external_order_id.parse::<u64>() {
            Ok(oid) => serde_json::json!(oid),
            Err(_) => serde_json::json!(cloid(client_order_id).ok_or_else(|| BrokerError::NoSuchOrder(format!("no venue id for {client_order_id}")))?),
        };
        let v = self.info(serde_json::json!({"type": "orderStatus", "user": self.account, "oid": oid})).await?;
        if v["status"].as_str() != Some("order") {
            return Err(BrokerError::NoSuchOrder(format!("Hyperliquid has no order {oid}")));
        }
        let o = &v["order"]["order"];
        Ok(BrokerOrderState { outcome: outcome(v["order"]["status"].as_str().unwrap_or("")), executed_qty: filled_qty(o), avg_px: 0.0 })
    }
}

#[async_trait::async_trait]
impl ExecutionSource for HyperliquidAdapter {
    async fn fills_since(&self, account_ref: &str, _scope: &str, from: Option<&Cursor>, since: DateTime<Utc>) -> Result<PullPage, BrokerError> {
        let start_ms = from.and_then(|c| c.0.parse::<i64>().ok()).unwrap_or_else(|| since.timestamp_millis());
        let rows = self
            .info(serde_json::json!({"type": "userFillsByTime", "user": self.account, "startTime": start_ms, "aggregateByTime": false}))
            .await?;
        Ok(fills_page(&rows, account_ref, start_ms))
    }

    async fn open_order_snapshot(&self, account_ref: &str) -> Result<Vec<VenueOrderUpdate>, BrokerError> {
        Ok(self.order_rows().await?.iter().filter_map(|o| order_update(o, "open", None, account_ref)).collect())
    }

    async fn scopes(&self, _account_ref: &str) -> Result<Vec<String>, BrokerError> {
        Ok(vec![String::new()])
    }

    async fn fundings_since(&self, account_ref: &str, since: DateTime<Utc>) -> Result<Vec<VenueFunding>, BrokerError> {
        let mut out = Vec::new();
        let mut start = since.timestamp_millis();
        loop {
            let rows = self.info(serde_json::json!({"type": "userFunding", "user": self.account, "startTime": start})).await?;
            let rows = rows.as_array().cloned().unwrap_or_default();
            out.extend(rows.iter().filter_map(|r| funding(r, account_ref)));
            let newest = rows.iter().filter_map(|r| r["time"].as_i64()).max();
            match newest {
                Some(t) if rows.len() >= FUNDING_PAGE && t >= start => start = t + 1,
                _ => return Ok(out),
            }
        }
    }

    fn hints(&self) -> PullHints {
        // The venue serves the 10000 newest fills, whatever their age.
        PullHints { intraday_secs: 60, max_history: None, per_symbol: false }
    }
}

#[async_trait::async_trait]
impl InstrumentProvider for HyperliquidAdapter {
    async fn list_instruments(&self) -> Result<Vec<BrokerInstrument>, BrokerError> {
        Ok(instruments(&self.info(serde_json::json!({"type": "meta"})).await?))
    }
}

/// Hyperliquid's daily close: the 00:00 UTC daily candle of the mainnet perpetual. Public, no key.
pub struct HyperliquidCloses {
    http: Client,
}

impl HyperliquidCloses {
    pub fn new() -> Self {
        Self { http: crate::md::closes::http_client() }
    }
}

impl Default for HyperliquidCloses {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn candle_request(coin: &str, session: chrono::NaiveDate) -> serde_json::Value {
    let start = crate::md::closes::utc_day_ms(session);
    serde_json::json!({"type": "candleSnapshot", "req": {"coin": coin, "interval": "1d", "startTime": start, "endTime": start}})
}

pub(crate) fn parse_close(rows: &serde_json::Value, session: chrono::NaiveDate) -> Option<f64> {
    let want = crate::md::closes::utc_day_ms(session);
    rows.as_array()?.iter().find(|c| c["t"].as_i64() == Some(want)).and_then(|c| num(&c["c"]))
}

#[async_trait::async_trait]
impl crate::md::closes::CloseSource for HyperliquidCloses {
    fn product(&self) -> &'static str {
        VENUE
    }

    async fn close(&self, inst: &dataprovider::InstrumentRef, session: chrono::NaiveDate) -> Result<Option<(f64, crate::md::closes::CloseKind)>, String> {
        if inst.venue.as_deref() != Some(VENUE) {
            return Ok(None);
        }
        let Some(coin) = coin_of(&inst.symbol) else { return Ok(None) };
        let resp = self
            .http
            .post(format!("{MAINNET_URL}/info"))
            .json(&candle_request(coin, session))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let rows: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
        Ok(parse_close(&rows, session).map(|px| (px, crate::md::closes::CloseKind::UtcClose)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORDER_ID: &str = "3f6b1c2e-8a4d-4e5f-9b21-1c2d3e4f5a6b";
    const BTC: Asset = Asset { index: 0, sz_decimals: 5 };

    fn sample(name: &str) -> serde_json::Value {
        let text = match name {
            "meta" => include_str!("testdata/meta.json"),
            "fills" => include_str!("testdata/user_fills_by_time.json"),
            "funding" => include_str!("testdata/user_funding.json"),
            "open_orders" => include_str!("testdata/frontend_open_orders.json"),
            "order_status" => include_str!("testdata/order_status.json"),
            "clearinghouse" => include_str!("testdata/clearinghouse_state.json"),
            "active_asset" => include_str!("testdata/active_asset_data.json"),
            other => panic!("no sample {other}"),
        };
        serde_json::from_str(text).unwrap()
    }

    fn req(order_type: &str, side: &str, qty: f64, limit: Option<f64>, stop: Option<f64>, tif: &str) -> BrokerOrderRequest {
        BrokerOrderRequest {
            order_id: ORDER_ID.into(),
            symbol: "BTC".into(),
            native_id: Some("BTC".into()),
            quantity: qty,
            side: side.into(),
            order_type: order_type.into(),
            time_in_force: tif.into(),
            limit_price: limit,
            stop_price: stop,
            external_account_ref: String::new(),
            legs: vec![],
            reduce_only: false,
            post_only: false,
        }
    }

    #[test]
    fn reduce_only_and_post_only_go_on_the_wire() {
        let reduce = BrokerOrderRequest { reduce_only: true, ..req("stop", "sell", 0.01, None, Some(90000.0), "gtc") };
        assert_eq!(first_order(&order_action(&reduce, BTC, None).unwrap())["r"], true);
        let maker = BrokerOrderRequest { post_only: true, ..req("limit", "buy", 0.01, Some(90000.0), None, "day") };
        let o = first_order(&order_action(&maker, BTC, None).unwrap());
        assert_eq!((o["t"].clone(), o["r"].clone()), (serde_json::json!({"limit": {"tif": "Alo"}}), false.into()));
        let crossing = BrokerOrderRequest { post_only: true, ..req("limit", "buy", 0.01, Some(90000.0), None, "ioc") };
        assert!(order_action(&crossing, BTC, None).is_err());
        let market = BrokerOrderRequest { post_only: true, ..req("market", "buy", 0.01, None, None, "ioc") };
        assert!(order_action(&market, BTC, Some(90000.0)).is_err());
    }

    #[test]
    fn margin_reads_the_account_and_each_position() {
        let m = margin(&sample("clearinghouse")).unwrap();
        assert_eq!((m.account_value, m.margin_used, m.maintenance_margin, m.available), (13109.482328, 4.967826, 0.0, 13104.514502));
        let eth = &m.positions[0];
        assert_eq!((eth.symbol.as_str(), eth.quantity, eth.liquidation_price), ("ETH", 0.0335, Some(2866.26936529)));
        assert_eq!(eth.leverage, Leverage { value: 20.0, mode: MarginMode::Isolated });
    }

    #[test]
    fn capacity_is_the_max_trade_size_per_side() {
        let c = capacity(&sample("active_asset")).unwrap();
        assert_eq!((c.symbol.as_str(), c.leverage, c.mark_price), ("APT", Leverage { value: 3.0, mode: MarginMode::Cross }, Some(4.4716)));
        assert_eq!((c.max_for("buy"), c.max_for("sell")), (24_836_370.44, 24_836_370.44));
    }

    fn first_order(action: &Msg) -> serde_json::Value {
        action.to_json()["orders"][0].clone()
    }

    #[test]
    fn a_limit_order_matches_the_signed_vector_bytes() {
        // The signing vector `limit_gtc_cloid` is this order with cloid ...abcd; our UUID differs only in "c".
        let a = order_action(&req("limit", "buy", 0.001, Some(95000.5), None, "gtc"), BTC, None).unwrap();
        let o = first_order(&a);
        assert_eq!((o["a"].clone(), o["b"].clone(), o["s"].clone(), o["r"].clone()), (0.into(), true.into(), "0.001".into(), false.into()));
        assert_eq!(o["t"], serde_json::json!({"limit": {"tif": "Gtc"}}));
        assert_eq!(o["c"], "0x3f6b1c2e8a4d4e5f9b211c2d3e4f5a6b");
        // 95000.5 has 6 significant figures; a buy rounds down, never through the book.
        assert_eq!(o["p"], "95000");
        assert_eq!(first_order(&order_action(&req("limit", "sell", 0.001, Some(95000.5), None, "day"), BTC, None).unwrap())["p"], "95001");
    }

    #[test]
    fn a_market_order_is_an_ioc_through_the_mid() {
        let o = first_order(&order_action(&req("market", "buy", 0.001, None, None, "day"), BTC, Some(95000.5)).unwrap());
        assert_eq!(o["t"], serde_json::json!({"limit": {"tif": "Ioc"}}));
        assert_eq!(o["p"], "99751");
        let o = first_order(&order_action(&req("market", "sell", 0.001, None, None, "day"), BTC, Some(95000.5)).unwrap());
        assert_eq!(o["p"], "90250");
    }

    #[test]
    fn stops_are_stop_loss_triggers() {
        let o = first_order(&order_action(&req("stop", "sell", 0.01, None, Some(90000.0), "gtc"), BTC, None).unwrap());
        assert_eq!(o["t"], serde_json::json!({"trigger": {"isMarket": true, "triggerPx": "90000", "tpsl": "sl"}}));
        let o = first_order(&order_action(&req("stop_limit", "buy", 0.01, Some(101000.0), Some(100000.0), "gtc"), BTC, None).unwrap());
        assert_eq!(o["t"]["trigger"]["isMarket"], false);
        assert_eq!(o["p"], "101000");
    }

    #[test]
    fn unsupported_orders_are_refused_before_sending() {
        assert!(order_action(&req("limit", "buy", 0.001, Some(1.0), None, "fok"), BTC, None).is_err());
        assert!(order_action(&req("limit", "buy", 0.000001, Some(1.0), None, "gtc"), BTC, None).is_err());
        assert!(order_action(&req("limit", "buy", 1.0, None, None, "gtc"), BTC, None).is_err());
        assert!(matches!(order_action(&req("trailing", "buy", 1.0, None, None, "gtc"), BTC, None), Err(BrokerError::NotConfigured(_))));
    }

    #[test]
    fn prices_keep_five_significant_figures_and_the_decimal_cap() {
        assert_eq!(venue_price(3000.0, 4, Round::Nearest), 3000.0);
        assert_eq!(venue_price(3001.23, 4, Round::Nearest), 3001.2);
        assert_eq!(venue_price(0.123456, 0, Round::Down), 0.12345);
        assert_eq!(venue_price(0.0012345678, 0, Round::Nearest), 0.001235);
        // szDecimals 2 allows 4 decimals at most
        assert_eq!(venue_price(1.234567, 2, Round::Nearest), 1.2346);
        assert_eq!(venue_size(1.23456, 2), 1.23);
    }

    #[test]
    fn order_answers_give_the_oid_or_the_reason() {
        let ok = |s: serde_json::Value| serde_json::json!({"type": "order", "data": {"statuses": [s]}});
        assert_eq!(placed(&ok(serde_json::json!({"resting": {"oid": 77}}))).unwrap().external_order_id, "77");
        assert_eq!(placed(&ok(serde_json::json!({"filled": {"totalSz": "0.1", "avgPx": "1", "oid": 78}}))).unwrap().external_order_id, "78");
        assert!(matches!(placed(&ok(serde_json::json!({"error": "Insufficient margin to place order."}))), Err(BrokerError::BrokerRejected(m)) if m.contains("margin")));
        assert!(matches!(placed(&ok(serde_json::json!({}))), Err(BrokerError::Network(_))));
        assert!(matches!(exchange_answer(serde_json::json!({"status": "err", "response": "User or API Wallet does not exist."})), Err(BrokerError::BrokerRejected(_))));
    }

    #[test]
    fn the_universe_lists_one_perpetual_per_coin() {
        let list = instruments(&sample("meta"));
        let btc = list.iter().find(|i| i.broker_symbol == "BTC").unwrap();
        assert_eq!(btc.definition.symbol, "BTC-PERP");
        assert_eq!(btc.definition.instrument_class, "PERPETUAL");
        assert_eq!(btc.definition.currency, "USDC");
        assert_eq!(btc.definition.price_precision, 1);
        assert_eq!(btc.definition.size_increment, 0.00001);
        assert_eq!(btc.definition.derivative.as_ref().unwrap().underlying_symbol, "BTC");
        assert!(btc.is_tradeable);
        assert!(!list.iter().find(|i| i.broker_symbol == "LOOM").unwrap().is_tradeable);
        assert_eq!(parse_assets(&sample("meta"))["ETH"], Asset { index: 1, sz_decimals: 4 });
    }

    #[test]
    fn fills_book_perps_only_with_the_trade_id() {
        let page = fills_page(&sample("fills"), "acc", 0);
        assert_eq!(page.fills.len(), 2, "the spot and HIP-3 rows are skipped");
        let f = &page.fills[0];
        assert_eq!((f.exec_id.as_str(), f.venue_order_id.as_str(), f.symbol.as_str()), ("118906512037719", "90542681", "AVAX"));
        assert!(f.buy);
        assert_eq!((f.qty, f.price), (93.53, 18.435));
        assert_eq!(f.fee, Some((0.01, "USDC".into())));
        assert_eq!(page.fills[1].client_order_id.as_deref(), Some(ORDER_ID));
        assert!(!page.more);
    }

    #[test]
    fn funding_is_booked_with_the_fee_sign() {
        let rows = sample("funding");
        let list: Vec<VenueFunding> = rows.as_array().unwrap().iter().filter_map(|r| funding(r, "acc")).collect();
        assert_eq!(list.len(), 2, "the HIP-3 row is skipped");
        assert_eq!(list[0].funding_id, "1681222254710-ETH");
        // the account received -3.625312, so it paid 3.625312
        assert!((list[0].amount - 3.625312).abs() < 1e-12);
        assert_eq!(list[0].position_qty, Some(49.1477));
        assert!((list[1].amount - -1.5).abs() < 1e-12);
    }

    #[test]
    fn open_orders_and_status_read_the_filled_part() {
        let rows = sample("open_orders");
        let snap: Vec<VenueOrderUpdate> = rows.as_array().unwrap().iter().filter_map(|o| order_update(o, "open", None, "acc")).collect();
        assert_eq!(snap.len(), 2);
        assert_eq!((snap[0].qty, snap[0].cum_qty, snap[0].buy), (5.0, 1.0, false));
        assert_eq!(snap[0].client_order_id.as_deref(), Some(ORDER_ID));
        assert_eq!((snap[1].order_type.as_str(), snap[1].stop_px), ("stop", Some(90000.0)));
        let s = sample("order_status");
        assert_eq!(outcome(s["order"]["status"].as_str().unwrap()), BrokerOrderOutcome::Filled);
        assert_eq!(filled_qty(&s["order"]["order"]), 0.0076);
        assert_eq!(outcome("perpMarginRejected"), BrokerOrderOutcome::Rejected);
        assert_eq!(outcome("reduceOnlyCanceled"), BrokerOrderOutcome::Canceled);
        assert_eq!(venue_status("scheduledCancel"), Some(VenueOrderStatus::Canceled));
    }

    #[test]
    fn a_close_is_the_daily_candle_of_the_session() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let t = crate::md::closes::utc_day_ms(day);
        let rows = serde_json::json!([{"t": t, "c": "95000.0"}, {"t": t + 86_400_000, "c": "1"}]);
        assert_eq!(parse_close(&rows, day), Some(95000.0));
        assert_eq!(candle_request("BTC", day)["req"]["interval"], "1d");
        assert_eq!(coin_of("BTC-PERP"), Some("BTC"));
    }

    #[test]
    fn addresses_are_checked() {
        assert!(HyperliquidAdapter::new("0x123", None, "PAPER").is_err());
        let a = HyperliquidAdapter::new("0x14791697260E4c9A71f18484C9f997B308e59325", None, "PAPER").unwrap();
        assert_eq!(a.account(), "0x14791697260e4c9a71f18484c9f997b308e59325");
        assert!(HyperliquidAdapter::new(a.account(), Some("zz"), "PAPER").is_err());
    }
}
