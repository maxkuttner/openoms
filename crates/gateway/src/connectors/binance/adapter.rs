//! Binance Spot broker adapter (testnet by default).
//!
//! Auth: an API key sent as the `X-MBX-APIKEY` header, plus an HMAC-SHA256
//! `signature` over the exact query string (signed with the secret) on SIGNED
//! endpoints. Every SIGNED request carries a `timestamp` (ms). Order/cancel/
//! account are all SIGNED.
//!
//! Symbol mapping: the OMS instrument's broker xref stores the Binance pair
//! (e.g. `BTCUSDT`) as `external_symbol` — used verbatim as the order `symbol` —
//! and the base asset (e.g. `BTC`) as `external_native_id`, which is what account
//! balances report and reconciliation matches on.

use base64::Engine;
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};

use crate::venue_event::{Cursor, ExecutionSource, PullHints, PullPage, VenueFill, VenueOrderStatus, VenueOrderUpdate};
use dataprovider::{InstrumentDef};
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer, SigningKey};
use reqwest::{Client, Method};
use tracing::info;

use crate::adapter::{
    BrokerAdapter, BrokerError, BrokerInstrument, BrokerOrderRequest,
    BrokerOrderResponse, InstrumentProvider,
};
use crate::contract::{BrokerOpenOrder, BrokerOrderOutcome, BrokerOrderState};

/// Read a Binance symbol filter's numeric field (e.g. LOT_SIZE.stepSize).
fn filter_val(filters: &[serde_json::Value], filter_type: &str, field: &str) -> Option<f64> {
    filters
        .iter()
        .find(|f| f["filterType"].as_str() == Some(filter_type))
        .and_then(|f| f[field].as_str())
        .and_then(|s| s.parse().ok())
}

/// Percent-encode every byte except the unreserved ones (`A-Z a-z 0-9 - _ . ~`).
/// Binance checks the signature against the encoded query, so we sign the
/// encoded form. Symbols can be non-ASCII (`币安人生USDT`).
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The query string to sign and send: each value percent-encoded.
fn signed_query(params: &[(&str, String)], recv_window_ms: u64, timestamp_ms: i64) -> String {
    let mut parts: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", pct_encode(v))).collect();
    parts.push(format!("recvWindow={recv_window_ms}&timestamp={timestamp_ms}"));
    parts.join("&")
}

/// Binance refuses a signed request that arrives later than this after its
/// `timestamp`, so a lost submit cannot be accepted after it.
pub const RECV_WINDOW_MS: u64 = 5_000;

/// A Binance Ed25519 API key, plus the FIX session it uses when the transport is FIX
/// (REST ignores the session fields).
/// Stored as `{"kind":"BinanceFix", …}` (see [`crate::credentials::BrokerCredentials`]).
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct BinanceCredentials {
    pub host: String,
    pub port: u16,
    pub sender_comp_id: String,
    pub target_comp_id: String,
    pub api_key: String,
    /// PEM contents, not a path. A filesystem path is precisely what stops a
    /// credential being configurable from anywhere but the server's shell.
    pub private_key: String,
}

impl BinanceCredentials {
    pub const KIND: &'static str = "BinanceFix";
}

#[derive(Clone)]
pub struct BinanceAdapter {
    client: Client,
    api_key: String,
    signing_key: SigningKey,
    base_url: &'static str,
    ws_url: &'static str,
}

impl BinanceAdapter {
    /// `private_key_pem` is the Ed25519 private key (PKCS#8 PEM) whose public key
    /// is registered on Binance for `api_key`.
    pub fn new(api_key: String, private_key_pem: &str, environment: &str) -> Result<Self, String> {
        let (base_url, ws_url) = if environment == "LIVE" {
            ("https://api.binance.com", "wss://ws-api.binance.com:443/ws-api/v3")
        } else {
            ("https://testnet.binance.vision", "wss://ws-api.testnet.binance.vision/ws-api/v3")
        };
        let signing_key = SigningKey::from_pkcs8_pem(private_key_pem)
            .map_err(|e| format!("invalid Ed25519 private key PEM: {e}"))?;
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Ok(Self { client, api_key, signing_key, base_url, ws_url })
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn ws_url(&self) -> &'static str {
        self.ws_url
    }

    /// Ed25519-sign a payload, base64-encoded — used for REST `signature` and the
    /// WS-API `session.logon` signature.
    pub fn sign(&self, payload: &str) -> String {
        let sig = self.signing_key.sign(payload.as_bytes());
        base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())
    }

    /// Send a SIGNED request: append `recvWindow` and `timestamp`, sign the encoded query,
    /// append the signature and attach the API-key header.
    pub(crate) async fn signed(
        &self,
        method: Method,
        endpoint: &str,
        params: &[(&str, String)],
    ) -> Result<reqwest::Response, BrokerError> {
        let ts = chrono::Utc::now().timestamp_millis();
        let query = signed_query(params, RECV_WINDOW_MS, ts);
        // The base64 signature can contain `+`, `/` and `=`, so encode it too.
        let signature = pct_encode(&self.sign(&query));
        let url = format!("{}{}?{}&signature={}", self.base_url, endpoint, query, signature);

        self.client
            .request(method, &url)
            .header("X-MBX-APIKEY", &self.api_key)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))
    }

    /// GET /api/v3/exchangeInfo — the full spot catalog as canonical instrument
    /// records + routing handles. Public (unsigned). Binance is the source of the
    /// master crypto instrument: the pair is the Symbol@Venue symbol, venue =
    /// BINANCE, currency = the quote asset, and the base asset is the routing native
    /// id (what account balances / recon match on). Only `TRADING` spot pairs.
    pub async fn list_spot_instruments(&self) -> Result<Vec<BrokerInstrument>, BrokerError> {
        let url = format!("{}/api/v3/exchangeInfo", self.base_url);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value =
            resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(parse_exchange_info(&body))
    }

    /// One pair's catalog entry (`exchangeInfo?symbol=`), for a pair a followed
    /// account traded that the catalog doesn't have yet.
    pub async fn symbol_instrument(&self, symbol: &str) -> Result<Option<BrokerInstrument>, BrokerError> {
        let url = format!("{}/api/v3/exchangeInfo?symbol={symbol}", self.base_url);
        let resp = self.client.get(&url).send().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(crate::adapter::http_failure(status, resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(parse_exchange_info(&body).into_iter().find(|i| i.broker_symbol == symbol))
    }

    /// Raw `myTrades` rows (GET /api/v3/myTrades, up to 1000 of the account's
    /// fills on `symbol`, from a trade id or a start time in milliseconds).
    pub(crate) async fn my_trades_body(&self, symbol: &str, from_trade_id: Option<i64>, start_time_ms: Option<i64>) -> Result<serde_json::Value, BrokerError> {
        let mut params = vec![("symbol", symbol.to_string()), ("limit", MY_TRADES_LIMIT.to_string())];
        match (from_trade_id, start_time_ms) {
            (Some(from), _) => params.push(("fromId", from.to_string())),
            (None, Some(start)) => params.push(("startTime", start.to_string())),
            (None, None) => {}
        }
        self.my_trades_query(&params).await
    }

    async fn my_trades_query(&self, params: &[(&'static str, String)]) -> Result<serde_json::Value, BrokerError> {
        let resp = self.signed(Method::GET, "/api/v3/myTrades", &params).await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(crate::adapter::http_failure(status, resp.text().await.unwrap_or_default()));
        }
        resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))
    }

    /// GET /api/v3/order — fetch one order's state (for startup reconciliation of
    /// routed orders). Needs the symbol alongside the order id.
    pub async fn get_order(
        &self,
        symbol: &str,
        external_order_id: &str,
    ) -> Result<serde_json::Value, BrokerError> {
        self.get_order_by(symbol, "", external_order_id).await
    }

    /// One order, by Binance's id when known, else by our client order id.
    pub(crate) async fn get_order_by(&self, symbol: &str, client_order_id: &str, external_order_id: &str) -> Result<serde_json::Value, BrokerError> {
        let params = order_lookup_params(symbol, client_order_id, external_order_id);
        let resp = self.signed(Method::GET, "/api/v3/order", &params).await?;
        if resp.status().is_success() {
            resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))
        } else {
            Err(lookup_error(resp.text().await.unwrap_or_default()))
        }
    }
}

/// A price or quantity as Binance accepts it: at most 8 decimals, no
/// exponent, trailing zeros dropped. Plain float formatting can print float
/// noise (`0.30000000000000004`), which Binance refuses as too precise.
fn decimal(value: f64) -> String {
    let fixed = format!("{value:.8}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" { "0".into() } else { trimmed.into() }
}

/// The `POST /api/v3/order` parameters. A stop-limit is `STOP_LOSS_LIMIT`:
/// `stopPrice` triggers it, `price` is its limit, and the venue wants a
/// `timeInForce`. Binance spot has no stop-market the OMS uses.
fn order_params(req: &BrokerOrderRequest) -> Result<Vec<(&'static str, String)>, BrokerError> {
    let mut params: Vec<(&'static str, String)> = vec![
        ("symbol", req.symbol.clone()), // the Binance pair, e.g. BTCUSDT
        ("side", req.side.to_uppercase()), // "buy"/"sell" -> BUY/SELL
        ("newClientOrderId", req.order_id.clone()), // our UUID, echoed on fills
        ("quantity", decimal(req.quantity)),
    ];
    // Day is meaningless on a 24/7 venue: treat as GTC.
    let tif = match req.time_in_force.to_uppercase().as_str() {
        "IOC" => "IOC",
        "FOK" => "FOK",
        _ => "GTC",
    };
    match req.order_type.as_str() {
        "market" => params.push(("type", "MARKET".to_string())),
        "limit" => {
            let price = req
                .limit_price
                .ok_or_else(|| BrokerError::BrokerRejected("limit order missing limit_price".into()))?;
            params.push(("type", "LIMIT".to_string()));
            params.push(("timeInForce", tif.to_string()));
            params.push(("price", decimal(price)));
        }
        "stop_limit" => {
            let price = req
                .limit_price
                .ok_or_else(|| BrokerError::BrokerRejected("stop-limit order missing limit_price".into()))?;
            let stop = req
                .stop_price
                .ok_or_else(|| BrokerError::BrokerRejected("stop-limit order missing stop_price".into()))?;
            params.push(("type", "STOP_LOSS_LIMIT".to_string()));
            params.push(("timeInForce", tif.to_string()));
            params.push(("price", decimal(price)));
            params.push(("stopPrice", decimal(stop)));
        }
        other => return Err(BrokerError::NotConfigured(format!("unsupported order type: {other}"))),
    }
    Ok(params)
}

/// The parameter names of one side of an OCO order list.
struct OcoSide {
    kind: &'static str,
    price: &'static str,
    stop_price: &'static str,
    tif: &'static str,
    client_id: &'static str,
}

const ABOVE: OcoSide = OcoSide { kind: "aboveType", price: "abovePrice", stop_price: "aboveStopPrice", tif: "aboveTimeInForce", client_id: "aboveClientOrderId" };
const BELOW: OcoSide = OcoSide { kind: "belowType", price: "belowPrice", stop_price: "belowStopPrice", tif: "belowTimeInForce", client_id: "belowClientOrderId" };

/// The `POST /api/v3/orderList/oco` parameters: a limit-maker order (the take-profit)
/// and a stop-loss-limit order. The higher price is the `above` side, so a buy pair
/// has its stop above and a sell pair has it below.
fn oco_params(group: &crate::adapter::BrokerGroup) -> Result<Vec<(&'static str, String)>, BrokerError> {
    let (limit, stop) = match group.orders.as_slice() {
        [a, b] if a.order_type == "limit" && b.order_type == "stop_limit" => (a, b),
        [a, b] if a.order_type == "stop_limit" && b.order_type == "limit" => (b, a),
        _ => return Err(BrokerError::BrokerRejected("a Binance OCO is one limit order and one stop-limit order".into())),
    };
    let missing = |what: &str| BrokerError::BrokerRejected(format!("an OCO order missing {what}"));
    let limit_px = limit.limit_price.ok_or_else(|| missing("limit_price"))?;
    let stop_limit_px = stop.limit_price.ok_or_else(|| missing("limit_price"))?;
    let stop_px = stop.stop_price.ok_or_else(|| missing("stop_price"))?;
    let (limit_side, stop_side) = if limit_px > stop_px { (ABOVE, BELOW) } else { (BELOW, ABOVE) };
    let tif = match stop.time_in_force.to_uppercase().as_str() {
        "IOC" => "IOC",
        "FOK" => "FOK",
        _ => "GTC",
    };
    Ok(vec![
        ("symbol", limit.symbol.clone()),
        ("side", limit.side.to_uppercase()),
        ("quantity", decimal(limit.quantity)),
        (limit_side.kind, "LIMIT_MAKER".to_string()),
        (limit_side.price, decimal(limit_px)),
        (limit_side.client_id, limit.order_id.clone()),
        (stop_side.kind, "STOP_LOSS_LIMIT".to_string()),
        (stop_side.price, decimal(stop_limit_px)),
        (stop_side.stop_price, decimal(stop_px)),
        (stop_side.tif, tif.to_string()),
        (stop_side.client_id, stop.order_id.clone()),
    ])
}

/// The venue ids of an OCO reply, one per order of the group, found by the client order id we sent.
fn oco_ids(group: &crate::adapter::BrokerGroup, reply: &serde_json::Value) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
    let listed = reply["orders"].as_array().map(Vec::as_slice).unwrap_or_default();
    group
        .orders
        .iter()
        .map(|o| {
            listed
                .iter()
                .find(|l| l["clientOrderId"].as_str() == Some(o.order_id.as_str()))
                .and_then(|l| l["orderId"].as_i64())
                .map(|id| BrokerOrderResponse { external_order_id: id.to_string() })
                .ok_or_else(|| BrokerError::Network(format!("Binance took the OCO but its reply does not name order {}: {reply}", o.order_id)))
        })
        .collect()
}

/// The order type of a venue order: the spot stop types by their OMS names,
/// any other type as Binance names it.
pub(crate) fn venue_order_type(binance_type: &str) -> String {
    match binance_type {
        "STOP_LOSS_LIMIT" => "stop_limit".into(),
        "STOP_LOSS" => "stop".into(),
        other if other.starts_with("TAKE_PROFIT") || other == "LIMIT_MAKER" => format!("unsupported:{other}"),
        other => other.into(),
    }
}

#[async_trait::async_trait]
impl BrokerAdapter for BinanceAdapter {
    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        crate::adapter::refuse_legs(req, "BINANCE")?;
        crate::adapter::refuse_flags(req, "BINANCE")?;
        let params = order_params(req)?;

        info!(symbol = %req.symbol, side = %req.side, "submitting order to Binance");

        let resp = self.signed(Method::POST, "/api/v3/order", &params).await?;
        if resp.status().is_success() {
            let body: serde_json::Value =
                resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
            // Binance returns orderId as a JSON number.
            let external_order_id = body["orderId"]
                .as_i64()
                .map(|id| id.to_string())
                .or_else(|| body["orderId"].as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            Ok(BrokerOrderResponse { external_order_id })
        } else {
            let status = resp.status().as_u16();
            Err(submit_error(status, resp.text().await.unwrap_or_default()))
        }
    }

    async fn submit_group(&self, group: &crate::adapter::BrokerGroup) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
        for req in &group.orders {
            crate::adapter::refuse_flags(req, "BINANCE")?;
        }
        if group.kind != crate::runtime::Contingency::Oco {
            return Err(BrokerError::BrokerRejected("Binance spot holds an OCO only, not a bracket".into()));
        }
        let params = oco_params(group)?;
        info!(symbol = %group.orders[0].symbol, "submitting OCO to Binance");
        let resp = self.signed(Method::POST, "/api/v3/orderList/oco", &params).await?;
        if resp.status().is_success() {
            let body: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
            oco_ids(group, &body)
        } else {
            let status = resp.status().as_u16();
            Err(submit_error(status, resp.text().await.unwrap_or_default()))
        }
    }

    async fn cancel_order(&self, external_order_id: &str, symbol: &str) -> Result<(), BrokerError> {
        // Binance requires the symbol to cancel a specific order.
        let params = [
            ("symbol", symbol.to_string()),
            ("orderId", external_order_id.to_string()),
        ];
        let resp = self.signed(Method::DELETE, "/api/v3/order", &params).await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(cancel_error(resp.text().await.unwrap_or_default()))
        }
    }

    /// GET /api/v3/openOrders — every currently-open order across all symbols in one
    /// signed call (the snapshot side of order reconciliation).
    async fn open_orders(&self) -> Result<Vec<BrokerOpenOrder>, BrokerError> {
        let resp = self.signed(Method::GET, "/api/v3/openOrders", &[]).await?;
        if !resp.status().is_success() {
            return Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value =
            resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(parse_open_orders(&body))
    }

    /// One order's current state via GET /api/v3/order, normalized to a
    /// [`BrokerOrderState`] for the reconcile shell.
    async fn order_status(
        &self,
        client_order_id: &str,
        external_order_id: &str,
        symbol: &str,
    ) -> Result<BrokerOrderState, BrokerError> {
        let order = self.get_order_by(symbol, client_order_id, external_order_id).await?;
        let (executed_qty, avg_px) = exec_stats(&order);
        let outcome = match order["status"].as_str().unwrap_or("") {
            "FILLED" => BrokerOrderOutcome::Filled,
            "CANCELED" => BrokerOrderOutcome::Canceled,
            "REJECTED" | "EXPIRED" => BrokerOrderOutcome::Rejected,
            _ => BrokerOrderOutcome::Working, // NEW / PARTIALLY_FILLED — still live
        };
        Ok(BrokerOrderState { outcome, executed_qty, avg_px })
    }
}

/// Parse `(executed_qty, avg_px)` from a Binance order JSON. `avg_px` is the executed
/// volume-weighted price (`cummulativeQuoteQty / executedQty`), 0 when nothing filled.
fn exec_stats(order: &serde_json::Value) -> (f64, f64) {
    let executed_qty: f64 =
        order["executedQty"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let quote: f64 =
        order["cummulativeQuoteQty"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let avg_px = if executed_qty > 0.0 { quote / executed_qty } else { 0.0 };
    (executed_qty, avg_px)
}

#[async_trait::async_trait]
impl InstrumentProvider for BinanceAdapter {
    /// The spot pairs.
    async fn list_instruments(&self) -> Result<Vec<BrokerInstrument>, BrokerError> {
        self.list_spot_instruments().await
    }
}

/// `GET /api/v3/order` parameters: by Binance's id when known, else by our
/// client order id.
pub(crate) fn order_lookup_params(symbol: &str, client_order_id: &str, external_order_id: &str) -> Vec<(&'static str, String)> {
    if external_order_id.is_empty() {
        vec![("symbol", symbol.to_string()), ("origClientOrderId", client_order_id.to_string())]
    } else {
        vec![("symbol", symbol.to_string()), ("orderId", external_order_id.to_string())]
    }
}

/// A failed order placement. Binance says -1007 / -1006 when it cannot tell
/// whether the order executed, and a 5xx likewise: not a rejection.
pub(crate) fn submit_error(status: u16, body: String) -> BrokerError {
    if body.contains("\"code\":-1007") || body.contains("\"code\":-1006") {
        BrokerError::Network(body)
    } else if status < 500 && status != 429 {
        BrokerError::BrokerRejected(reject_reason(&body))
    } else {
        crate::adapter::http_failure(status, body)
    }
}

/// `-2021: Order would immediately trigger.` from `{"code":-2021,"msg":"..."}`;
/// a body that is not that shape stays as it is.
fn reject_reason(body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    match (v["code"].as_i64(), v["msg"].as_str()) {
        (Some(code), Some(msg)) => format!("{code}: {msg}"),
        _ => body.to_string(),
    }
}

/// A failed cancel: Binance's -2011 ("Unknown order sent") means no open order
/// has that id any more: it filled, was cancelled, or never existed.
pub(crate) fn cancel_error(body: String) -> BrokerError {
    if body.contains("\"code\":-2011") {
        BrokerError::NoSuchOrder(body)
    } else {
        BrokerError::BrokerRejected(body)
    }
}

/// A failed order lookup: Binance's -2013 means it has no such order.
pub(crate) fn lookup_error(body: String) -> BrokerError {
    if body.contains("\"code\":-2013") {
        BrokerError::NoSuchOrder(body)
    } else {
        BrokerError::BrokerRejected(body)
    }
}

/// `GET /api/v3/openOrders` as snapshot rows.
pub(crate) fn parse_open_orders(body: &serde_json::Value) -> Vec<BrokerOpenOrder> {
    body.as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let (executed_qty, _) = exec_stats(o);
            Some(BrokerOpenOrder {
                client_order_id: o["clientOrderId"].as_str()?.to_string(),
                venue_order_id: o["orderId"].as_i64().map(|i| i.to_string()).unwrap_or_default(),
                symbol: o["symbol"].as_str()?.to_string(),
                executed_qty,
            })
        })
        .collect()
}

/// `exchangeInfo` as catalog rows: canonical instrument records plus routing
/// handles. Binance is the source of the master crypto instrument: the pair is
/// the symbol, venue BINANCE, currency the quote asset, and the base asset the
/// routing native id. Spot pairs only.
pub(crate) fn parse_exchange_info(body: &serde_json::Value) -> Vec<BrokerInstrument> {
    let symbols = body["symbols"].as_array().cloned().unwrap_or_default();
    symbols
        .iter()
        .filter_map(|s| {
            let pair = s["symbol"].as_str()?.to_string();
            let base = s["baseAsset"].as_str()?.to_string();
            let quote = s["quoteAsset"].as_str()?.to_string();
            let is_spot = s["isSpotTradingAllowed"].as_bool().unwrap_or(true);
            if !is_spot {
                return None;
            }
            let filters: Vec<serde_json::Value> =
                s["filters"].as_array().cloned().unwrap_or_default();
            let definition = InstrumentDef {
                symbol: pair.clone(),
                venue: "BINANCE".to_string(),
                currency: quote,
                asset_class: "CRYPTO".to_string(),
                instrument_class: "SPOT".to_string(),
                name: None,
                price_precision: s["quoteAssetPrecision"].as_i64().unwrap_or(8) as i32,
                price_increment: filter_val(&filters, "PRICE_FILTER", "tickSize").unwrap_or(0.0),
                size_increment: filter_val(&filters, "LOT_SIZE", "stepSize").unwrap_or(0.0),
                lot_size: None,
                contract_size: 1.0,
                native_id: Some(base), // base asset — what recon matches balances on
                provider_exchange: Some("BINANCE".to_string()),
                derivative: None,
            };
            Some(BrokerInstrument {
                broker_symbol: pair,
                broker_exchange: Some("BINANCE".to_string()),
                is_tradeable: s["status"].as_str() == Some("TRADING"),
                min_quantity: filter_val(&filters, "LOT_SIZE", "minQty"),
                max_quantity: filter_val(&filters, "LOT_SIZE", "maxQty"),
                min_notional: filter_val(&filters, "NOTIONAL", "minNotional")
                    .or_else(|| filter_val(&filters, "MIN_NOTIONAL", "minNotional")),
                max_notional: None,
                definition,
            })
        })
        .collect()
}

/// `myTrades` rows as venue fills (the history carries no client order id).
pub(crate) fn parse_my_trades(body: &serde_json::Value, account_ref: &str) -> Vec<VenueFill> {
    body.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some(VenueFill {
                exec_id: super::fill_exec_id(t["symbol"].as_str()?, &t["id"].as_i64()?.to_string(), t["isBuyer"].as_bool()?),
                venue_order_id: t["orderId"].as_i64()?.to_string(),
                client_order_id: None,
                account_ref: account_ref.to_string(),
                symbol: t["symbol"].as_str()?.to_string(),
                buy: t["isBuyer"].as_bool()?,
                qty: t["qty"].as_str()?.parse().ok()?,
                price: t["price"].as_str()?.parse().ok()?,
                fee: match (t["commission"].as_str().and_then(|v| v.parse::<f64>().ok()), t["commissionAsset"].as_str()) {
                    (Some(a), Some(c)) if a != 0.0 && !c.is_empty() => Some((a, c.to_string())),
                    _ => None,
                },
                executed_at: t["time"].as_i64().and_then(|ms| Utc.timestamp_millis_opt(ms).single()),
            })
        })
        .collect()
}

/// Most rows one `myTrades` call returns.
const MY_TRADES_LIMIT: usize = 1000;
/// The `fromId` of the next `myTrades` call: after the cursor's trade id, or
/// the symbol's oldest trade when there is no cursor yet (paging by id costs
/// one call per 1000 trades, where scanning time windows costs one per day).
pub(crate) fn from_id(from: Option<&Cursor>) -> i64 {
    from.and_then(|c| c.0.parse::<i64>().ok()).map_or(0, |id| id + 1)
}

/// `myTrades` rows as a pull page: the next cursor is the last trade id (empty
/// when there were none), and a full page (`limit` rows) means there may be
/// more. Rows executed before `since` are dropped (on every page); the
/// cursor still moves past them.
pub(crate) fn trades_page(body: &serde_json::Value, account_ref: &str, limit: usize, since: DateTime<Utc>) -> PullPage {
    let rows = body.as_array().map(Vec::len).unwrap_or(0);
    let all = parse_my_trades(body, account_ref);
    // The cursor is the raw trade id (`fromId`), not the prefixed exec id.
    let next = Cursor(
        body.as_array()
            .and_then(|a| a.iter().rev().find_map(|t| t["id"].as_i64()))
            .map(|id| id.to_string())
            .unwrap_or_default(),
    );
    let fills = all
        .into_iter()
        .filter(|t| match t.executed_at {
            Some(at) => at >= since,
            _ => true,
        })
        .collect();
    PullPage { fills, next, more: rows >= limit }
}

/// `GET /api/v3/openOrders` as the venue's view of each open order.
pub(crate) fn parse_open_order_snapshot(body: &serde_json::Value, account_ref: &str) -> Vec<VenueOrderUpdate> {
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok());
    body.as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let order_type = venue_order_type(o["type"].as_str().unwrap_or(""));
            Some(VenueOrderUpdate {
                venue_order_id: o["orderId"].as_i64()?.to_string(),
                parent_venue_order_id: None,
                client_order_id: o["clientOrderId"].as_str().filter(|c| !c.is_empty()).map(str::to_string),
                account_ref: account_ref.to_string(),
                symbol: o["symbol"].as_str()?.to_string(),
                buy: o["side"].as_str()? == "BUY",
                limit_px: if order_type == "MARKET" { None } else { num(&o["price"]).filter(|p| *p != 0.0) },
                stop_px: if order_type.starts_with("stop") { num(&o["stopPrice"]).filter(|p| *p != 0.0) } else { None },
                order_type,
                qty: num(&o["origQty"])?,
                status: VenueOrderStatus::Working,
                cum_qty: num(&o["executedQty"]).unwrap_or(0.0),
                ts: o["updateTime"].as_i64().or(o["time"].as_i64()).and_then(|ms| Utc.timestamp_millis_opt(ms).single()),
                created_at: o["time"].as_i64().and_then(|ms| Utc.timestamp_millis_opt(ms).single()),
            })
        })
        .collect()
}

/// The distinct symbols of `open`, sorted.
pub(crate) fn open_order_symbols(open: &[VenueOrderUpdate]) -> Vec<String> {
    open.iter().map(|o| o.symbol.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

/// Binance serves executions one symbol at a time (`myTrades`), so a scope is
/// a symbol. One API key is one account, so `account_ref` is only echoed into
/// what is returned.
#[async_trait]
impl ExecutionSource for BinanceAdapter {
    async fn fills_since(
        &self,
        account_ref: &str,
        scope: &str,
        from: Option<&Cursor>,
        since: DateTime<Utc>,
    ) -> Result<PullPage, BrokerError> {
        let params = vec![
            ("symbol", scope.to_string()),
            ("limit", MY_TRADES_LIMIT.to_string()),
            ("fromId", from_id(from).to_string()),
        ];
        let body = self.my_trades_query(&params).await?;
        Ok(trades_page(&body, account_ref, MY_TRADES_LIMIT, since))
    }

    async fn open_order_snapshot(&self, account_ref: &str) -> Result<Vec<VenueOrderUpdate>, BrokerError> {
        let resp = self.signed(Method::GET, "/api/v3/openOrders", &[]).await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(crate::adapter::http_failure(status, resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(parse_open_order_snapshot(&body, account_ref))
    }

    /// The symbols of the account's open orders. The OMS adds the symbols it
    /// has orders on for the account, since it holds them and this crate has
    /// no database (see the OMS reconciler's `scopes`).
    async fn scopes(&self, account_ref: &str) -> Result<Vec<String>, BrokerError> {
        Ok(open_order_symbols(&self.open_order_snapshot(account_ref).await?))
    }

    /// GET /api/v3/account (weight 20): assets with free + locked above zero.
    async fn held_assets(&self, _account_ref: &str) -> Result<Vec<String>, BrokerError> {
        let resp = self.signed(Method::GET, "/api/v3/account", &[("omitZeroBalances", "true".to_string())]).await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(crate::adapter::http_failure(status, resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(nonzero_assets(&body))
    }

    fn hints(&self) -> PullHints {
        PullHints { intraday_secs: 60, max_history: None, per_symbol: true }
    }
}

/// The assets of `/api/v3/account` `balances` whose free + locked is above zero.
pub(crate) fn nonzero_assets(body: &serde_json::Value) -> Vec<String> {
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    body["balances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| num(&b["free"]) + num(&b["locked"]) > 0.0)
        .filter_map(|b| b["asset"].as_str().map(str::to_string))
        .collect()
}

/// Binance's public REST host for daily candles (production: closes are market data).
const CLOSES_URL: &str = "https://api.binance.com";

/// The 1d kline that opens at `session` 00:00 UTC.
pub(crate) fn daily_close_url(symbol: &str, session: chrono::NaiveDate) -> String {
    let start = crate::md::closes::utc_day_ms(session);
    format!("{CLOSES_URL}/api/v3/klines?symbol={symbol}&interval=1d&startTime={start}&limit=1")
}

/// The close of `session`'s daily kline. `startTime` returns the first bar at
/// or after it, so a bar opening on another day means none for `session`.
pub(crate) fn parse_daily_close(body: &serde_json::Value, session: chrono::NaiveDate) -> Result<Option<f64>, String> {
    let Some(rows) = body.as_array() else {
        return Err(format!("klines: {}", body.get("msg").and_then(|m| m.as_str()).unwrap_or("unexpected answer")));
    };
    let want = crate::md::closes::utc_day_ms(session);
    Ok(rows
        .iter()
        .find(|r| r.get(0).and_then(|t| t.as_i64()) == Some(want))
        .and_then(|r| r.get(4).and_then(crate::md::closes::json_f64)))
}

/// Binance's official daily close: the 00:00 UTC daily kline (public, no key).
pub struct BinanceCloses {
    http: Client,
}

impl BinanceCloses {
    pub fn new() -> Self {
        Self { http: crate::md::closes::http_client() }
    }
}

impl Default for BinanceCloses {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl crate::md::closes::CloseSource for BinanceCloses {
    fn product(&self) -> &'static str {
        "BINANCE"
    }

    async fn close(&self, inst: &dataprovider::InstrumentRef, session: chrono::NaiveDate) -> Result<Option<(f64, crate::md::closes::CloseKind)>, String> {
        // Own venue only: the same pair on another exchange is that exchange's close.
        if inst.venue.as_deref() != Some(self.product()) {
            return Ok(None);
        }
        let body = crate::md::closes::get_json(&self.http, &daily_close_url(&inst.symbol, session)).await?;
        Ok(parse_daily_close(&body, session)?.map(|px| (px, crate::md::closes::CloseKind::UtcClose)))
    }
}

/// Klines per request (Binance's maximum).
const KLINES_PAGE: usize = 1000;

fn tier_interval(tier: crate::md::bars::BarTier) -> (&'static str, i64) {
    use crate::md::bars::BarTier;
    match tier {
        BarTier::M1 => ("1m", 60_000),
        BarTier::H1 => ("1h", 3_600_000),
        BarTier::D1 => ("1d", 86_400_000),
    }
}

/// One page of klines: up to 1000 bars opening in `[start_ms, end_ms]`.
pub(crate) fn klines_url(symbol: &str, tier: crate::md::bars::BarTier, start_ms: i64, end_ms: i64) -> String {
    let (interval, _) = tier_interval(tier);
    format!("{CLOSES_URL}/api/v3/klines?symbol={symbol}&interval={interval}&startTime={start_ms}&endTime={end_ms}&limit={KLINES_PAGE}")
}

/// Decode a klines answer into venue bars (open time, OHLC, base volume).
pub(crate) fn parse_klines(body: &serde_json::Value) -> Result<Vec<crate::md::bars::Bar>, String> {
    use crate::md::closes::json_f64;
    let Some(rows) = body.as_array() else {
        return Err(format!("klines: {}", body.get("msg").and_then(|m| m.as_str()).unwrap_or("unexpected answer")));
    };
    rows.iter()
        .map(|r| {
            let f = |i: usize| r.get(i).and_then(json_f64).ok_or_else(|| format!("klines: bad field {i}"));
            let open_ms = r.get(0).and_then(|t| t.as_i64()).ok_or("klines: bad open time")?;
            Ok(crate::md::bars::Bar {
                open_time: Utc.timestamp_millis_opt(open_ms).single().ok_or("klines: bad open time")?,
                open: f(1)?,
                high: f(2)?,
                low: f(3)?,
                close: f(4)?,
                volume: Some(f(5)?),
                origin: crate::md::bars::BarOrigin::Venue,
                product: "BINANCE".into(),
            })
        })
        .collect()
}

/// Binance's bar history: public klines (no key).
pub struct BinanceBars {
    http: Client,
}

impl BinanceBars {
    pub fn new() -> Self {
        Self { http: crate::md::closes::http_client() }
    }
}

impl Default for BinanceBars {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl crate::md::bars::BarSource for BinanceBars {
    fn product(&self) -> &'static str {
        "BINANCE"
    }

    async fn bars(&self, inst: &dataprovider::InstrumentRef, tier: crate::md::bars::BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<crate::md::bars::Bar>, crate::md::bars::FetchError> {
        // Own venue only: the same pair on another exchange has that exchange's bars.
        if inst.venue.as_deref() != Some(self.product()) {
            return Ok(Vec::new());
        }
        let (_, step) = tier_interval(tier);
        let (to_ms, mut start) = (to.timestamp_millis(), from.timestamp_millis());
        let mut out = Vec::new();
        while start < to_ms {
            // A failure keeps the pages already read: they answer [from, start).
            let stop = |message: String, out: Vec<crate::md::bars::Bar>| {
                let covered = DateTime::from_timestamp_millis(start).filter(|_| start > from.timestamp_millis()).map(|s| (from, s));
                crate::md::bars::FetchError::partial(message, out, covered)
            };
            let body = match crate::md::closes::get_json(&self.http, &klines_url(&inst.symbol, tier, start, to_ms - 1)).await {
                Ok(b) => b,
                Err(e) => return Err(stop(e, out)),
            };
            let page = match parse_klines(&body) {
                Ok(p) => p,
                Err(e) => return Err(stop(e, out)),
            };
            let Some(last) = page.last().map(|b| b.open_time.timestamp_millis()) else { break };
            out.extend(page.into_iter().filter(|b| b.open_time >= from && b.open_time < to));
            if last + step <= start {
                break;
            }
            start = last + step;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_non_ascii_symbol_is_signed_in_its_encoded_form() {
        let q = super::signed_query(&[("symbol", "币安人生USDT".to_string()), ("limit", "1000".to_string())], 5000, 1);
        assert_eq!(q, "symbol=%E5%B8%81%E5%AE%89%E4%BA%BA%E7%94%9FUSDT&limit=1000&recvWindow=5000&timestamp=1");
    }

    #[test]
    fn ascii_values_and_the_base64_signature_encode_as_before() {
        let q = super::signed_query(&[("symbol", "BTCUSDT".to_string()), ("quantity", "0.001".to_string())], 5000, 7);
        assert_eq!(q, "symbol=BTCUSDT&quantity=0.001&recvWindow=5000&timestamp=7");
        assert_eq!(super::pct_encode("a+b/c="), "a%2Bb%2Fc%3D");
        assert_eq!(super::signed_query(&[], 5000, 7), "recvWindow=5000&timestamp=7");
    }

    #[test]
    fn decimals_carry_no_float_noise_or_exponent() {
        assert_eq!(super::decimal(0.1 + 0.2), "0.3");
        assert_eq!(super::decimal(64000.0), "64000");
        assert_eq!(super::decimal(0.00001), "0.00001");
        assert_eq!(super::decimal(1e-9), "0");
    }
    use super::*;

    #[test]
    fn held_assets_are_the_nonzero_balances() {
        let body = serde_json::json!({ "balances": [
            { "asset": "BTC", "free": "0.5", "locked": "0" },
            { "asset": "ETH", "free": "0", "locked": "1.2" },
            { "asset": "BNB", "free": "0.00000000", "locked": "0.00000000" },
        ]});
        assert_eq!(nonzero_assets(&body), ["BTC", "ETH"]);
    }

    #[test]
    fn my_trades_page_maps_to_venue_fills_with_next_cursor() {
        let body = serde_json::json!([
            { "symbol": "BTCUSDT", "id": 501, "orderId": 9001, "price": "64000.5", "qty": "0.25", "isBuyer": true, "time": 1700000000000i64, "commission": "0.01", "commissionAsset": "BNB" },
            { "symbol": "BTCUSDT", "id": 502, "orderId": 9003, "price": "64010", "qty": "0.1", "isBuyer": false, "commission": "0", "commissionAsset": "USDT" },
        ]);
        let page = trades_page(&body, "acct-1", 1000, DateTime::<Utc>::MIN_UTC);
        assert_eq!(page.fills.len(), 2);
        let f = &page.fills[0];
        assert_eq!((f.exec_id.as_str(), f.venue_order_id.as_str(), f.account_ref.as_str(), f.symbol.as_str()), ("BTCUSDT:501:B", "9001", "acct-1", "BTCUSDT"));
        assert_eq!((f.buy, f.qty, f.price, f.client_order_id.clone()), (true, 0.25, 64000.5, None));
        assert_eq!(f.fee, Some((0.01, "BNB".into())));
        assert_eq!(page.fills[1].fee, None);
        assert_eq!(page.next, crate::venue_event::Cursor("502".into()));
        assert!(!page.more, "a short page is the last");
        let full = trades_page(&body, "acct-1", 2, DateTime::<Utc>::MIN_UTC);
        assert!(full.more, "a full page asks for the next");
    }

    #[test]
    fn a_trade_id_cursor_pages_from_the_next_id() {
        // `fromId` is inclusive, so the cursor's own trade is not pulled again.
        assert_eq!(from_id(Some(&crate::venue_event::Cursor("502".into()))), 503);
    }

    #[test]
    fn no_cursor_starts_from_id_zero_and_filters_by_since() {
        assert_eq!(from_id(None), 0);
        let body = serde_json::json!([
            { "symbol": "X", "id": 1, "orderId": 1, "price": "1", "qty": "1", "isBuyer": true, "time": 1000i64 },
            { "symbol": "X", "id": 2, "orderId": 1, "price": "1", "qty": "1", "isBuyer": true, "time": 3000i64 },
        ]);
        let page = trades_page(&body, "a", 1000, Utc.timestamp_millis_opt(2000).unwrap());
        assert_eq!(page.fills.iter().map(|f| f.exec_id.as_str()).collect::<Vec<_>>(), ["X:2:B"]);
        assert_eq!(page.next.0, "2");
        // Only old trades: none booked, but the cursor still moves past them.
        let page = trades_page(&body, "a", 1000, Utc.timestamp_millis_opt(9000).unwrap());
        assert!(page.fills.is_empty());
        assert_eq!(page.next.0, "2");
    }

    #[test]
    fn empty_symbol_costs_one_call_and_leaves_cursor_empty() {
        let page = trades_page(&serde_json::json!([]), "a", 1000, Utc::now());
        assert_eq!(page, PullPage { fills: vec![], next: crate::venue_event::Cursor(String::new()), more: false });
    }

    #[test]
    fn since_filter_applies_on_every_page_of_an_anchored_scan() {
        // A two-page history (limit 2), every row older than `since` except id 4.
        let row = |id: i64, ms: i64| serde_json::json!({ "symbol": "X", "id": id, "orderId": 1, "price": "1", "qty": "1", "isBuyer": true, "time": ms });
        let history = [row(1, 100), row(2, 200), row(3, 300), row(4, 5000)];
        let since = Utc.timestamp_millis_opt(1000).unwrap();
        let mut from: Option<crate::venue_event::Cursor> = None;
        let mut booked = vec![];
        loop {
            let start = from_id(from.as_ref()) as usize;
            let body = serde_json::Value::Array(history.iter().filter(|r| r["id"].as_i64().unwrap() as usize >= start).take(2).cloned().collect());
            let page = trades_page(&body, "a", 2, since);
            booked.extend(page.fills.iter().map(|f| f.exec_id.clone()));
            if !page.more {
                break;
            }
            from = Some(page.next);
        }
        assert_eq!(booked, ["X:4:B"], "old rows on page 2 are dropped too");
    }

    #[test]
    fn open_orders_snapshot_maps_to_working_updates() {
        let body = serde_json::json!([
            { "symbol": "BTCUSDT", "orderId": 9001, "clientOrderId": "mm1", "side": "SELL", "type": "LIMIT", "origQty": "1.5", "price": "64000", "executedQty": "0.5", "time": 1700000000000i64 },
        ]);
        let snap = parse_open_order_snapshot(&body, "acct-1");
        assert_eq!(snap.len(), 1);
        let o = &snap[0];
        assert_eq!((o.venue_order_id.as_str(), o.client_order_id.as_deref(), o.account_ref.as_str(), o.buy), ("9001", Some("mm1"), "acct-1", false));
        assert_eq!((o.qty, o.limit_px, o.cum_qty, o.status.clone()), (1.5, Some(64000.0), 0.5, crate::venue_event::VenueOrderStatus::Working));
    }

    #[test]
    fn scopes_are_open_order_symbols_and_hints_are_per_symbol() {
        let body = serde_json::json!([
            { "symbol": "ETHUSDT", "orderId": 1, "clientOrderId": "a", "side": "BUY", "type": "LIMIT", "origQty": "1", "price": "1", "executedQty": "0" },
            { "symbol": "BTCUSDT", "orderId": 2, "clientOrderId": "b", "side": "BUY", "type": "LIMIT", "origQty": "1", "price": "1", "executedQty": "0" },
            { "symbol": "ETHUSDT", "orderId": 3, "clientOrderId": "c", "side": "BUY", "type": "LIMIT", "origQty": "1", "price": "1", "executedQty": "0" },
        ]);
        assert_eq!(open_order_symbols(&parse_open_order_snapshot(&body, "")), vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()]);
        let a = BinanceAdapter::new("k".into(), "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIAGvAMHEDQzczRRSN2T3AYeEUyaWSwA6GXlSZ2hjM8TC\n-----END PRIVATE KEY-----\n", "PAPER").unwrap();
        assert_eq!(crate::venue_event::ExecutionSource::hints(&a), crate::venue_event::PullHints { intraday_secs: 60, max_history: None, per_symbol: true });
    }

    #[test]
    fn two_symbols_sharing_a_trade_id_both_book() {
        // Binance trade ids are per symbol: id 501 on BTCUSDT and on ETHUSDT are two fills.
        let body = serde_json::json!([
            { "symbol": "BTCUSDT", "id": 501, "orderId": 1, "price": "1", "qty": "1", "isBuyer": true },
            { "symbol": "ETHUSDT", "id": 501, "orderId": 2, "price": "1", "qty": "1", "isBuyer": true },
        ]);
        let page = trades_page(&body, "a", 1000, DateTime::<Utc>::MIN_UTC);
        let ids: std::collections::HashSet<_> = page.fills.iter().map(|f| f.exec_id.clone()).collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(page.next.0, "501", "the cursor stays the raw trade id");
    }

    #[test]
    fn self_trade_both_sides_book() {
        // A self-trade: both sides carry the same trade id on one account.
        let body = serde_json::json!([
            { "symbol": "BTCUSDT", "id": 7, "orderId": 1, "price": "1", "qty": "1", "isBuyer": true },
            { "symbol": "BTCUSDT", "id": 7, "orderId": 2, "price": "1", "qty": "1", "isBuyer": false },
        ]);
        let fills = parse_my_trades(&body, "a");
        assert_ne!(fills[0].exec_id, fills[1].exec_id);
    }

    #[test]
    fn my_trades_parse_into_venue_fills() {
        let body = serde_json::json!([
            { "symbol": "BTCUSDT", "id": 501, "orderId": 9001, "price": "64000.5", "qty": "0.25", "isBuyer": true, "time": 1700000000000i64, "commission": "0.01", "commissionAsset": "BNB" },
            { "symbol": "BTCUSDT", "id": 502, "orderId": 9003, "price": "64010", "qty": "0.1", "isBuyer": false },
        ]);
        let fills = parse_my_trades(&body, "acct-1");
        assert_eq!(fills.len(), 2);
        assert_eq!((fills[0].exec_id.as_str(), fills[0].venue_order_id.as_str(), fills[0].buy, fills[0].qty), ("BTCUSDT:501:B", "9001", true, 0.25));
        assert!(!fills[1].buy);
        assert_eq!(fills[0].fee, Some((0.01, "BNB".into())));
        assert_eq!(fills[0].account_ref, "acct-1");
        assert!(fills[0].executed_at.is_some());
    }

    #[test]
    fn instrument_from_exchange_info() {
        let body = serde_json::json!({ "symbols": [{
            "symbol": "SOLBTC", "baseAsset": "SOL", "quoteAsset": "BTC", "status": "TRADING", "quoteAssetPrecision": 8,
            "filters": [
                { "filterType": "PRICE_FILTER", "tickSize": "0.0000001" },
                { "filterType": "LOT_SIZE", "stepSize": "0.001", "minQty": "0.001", "maxQty": "9000" }
            ]
        }]});
        let list = parse_exchange_info(&body);
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].broker_symbol.as_str(), list[0].definition.currency.as_str()), ("SOLBTC", "BTC"));
        assert!(list[0].is_tradeable);
    }

    #[test]
    fn an_unknown_execution_status_is_not_a_rejection() {
        assert!(matches!(submit_error(400, r#"{"code":-1007,"msg":"Timeout waiting for response"}"#.into()), BrokerError::Network(_)));
        assert!(matches!(submit_error(400, r#"{"code":-1006,"msg":"Unexpected response"}"#.into()), BrokerError::Network(_)));
        assert!(matches!(submit_error(503, "".into()), BrokerError::Network(_)));
        assert!(matches!(submit_error(400, r#"{"code":-2010,"msg":"insufficient balance"}"#.into()), BrokerError::BrokerRejected(_)));
    }

    fn stop_limit_req() -> BrokerOrderRequest {
        BrokerOrderRequest {
            order_id: "o-1".into(),
            symbol: "BTCUSDT".into(),
            native_id: None,
            quantity: 0.001,
            side: "sell".into(),
            order_type: "stop_limit".into(),
            time_in_force: "day".into(),
            limit_price: Some(59900.0),
            stop_price: Some(60000.0),
            external_account_ref: "acc".into(),
            legs: vec![],
            reduce_only: false,
            post_only: false,
        }
    }

    #[test]
    fn stop_limit_params_are_stop_loss_limit() {
        let params = order_params(&stop_limit_req()).unwrap();
        let get = |k: &str| params.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!(
            (get("type"), get("stopPrice"), get("price"), get("timeInForce"), get("side")),
            (Some("STOP_LOSS_LIMIT"), Some("60000"), Some("59900"), Some("GTC"), Some("SELL"))
        );
    }

    #[test]
    fn a_stop_limit_needs_both_prices_and_a_plain_stop_is_refused() {
        let no_stop = BrokerOrderRequest { stop_price: None, ..stop_limit_req() };
        assert!(matches!(order_params(&no_stop), Err(BrokerError::BrokerRejected(_))));
        let no_limit = BrokerOrderRequest { limit_price: None, ..stop_limit_req() };
        assert!(matches!(order_params(&no_limit), Err(BrokerError::BrokerRejected(_))));
        let stop = BrokerOrderRequest { order_type: "stop".into(), ..stop_limit_req() };
        assert!(matches!(order_params(&stop), Err(BrokerError::NotConfigured(_))));
    }

    #[test]
    fn stop_limit_reject_is_a_broker_rejection_not_a_network_error() {
        let body = include_str!("testdata/order_stop_limit_rejected.json");
        assert!(body.contains("-2021"));
        assert!(matches!(submit_error(400, body.into()), BrokerError::BrokerRejected(m) if m == "-2021: Order would immediately trigger."));
    }

    #[test]
    fn take_profit_and_limit_maker_are_unsupported_types() {
        for t in ["TAKE_PROFIT", "TAKE_PROFIT_LIMIT", "LIMIT_MAKER"] {
            assert!(crate::venue_event::is_unsupported_type(&venue_order_type(t)), "{t}");
        }
        assert_eq!(venue_order_type("LIMIT"), "LIMIT");
    }

    #[test]
    fn open_stop_order_parses_back_to_stop() {
        let body: serde_json::Value = serde_json::from_str(include_str!("testdata/open_orders_stop_limit.json")).unwrap();
        let rows = parse_open_order_snapshot(&body, "a");
        assert_eq!((rows[0].order_type.as_str(), rows[0].limit_px, rows[0].stop_px), ("stop_limit", Some(59900.0), Some(60000.0)));
    }

    #[test]
    fn open_orders_carry_the_venue_order_id() {
        let body = serde_json::json!([{ "orderId": 42, "clientOrderId": "c-1", "symbol": "BTCUSDT", "executedQty": "0", "cummulativeQuoteQty": "0" }]);
        assert_eq!(parse_open_orders(&body)[0].venue_order_id, "42");
    }

    #[test]
    fn order_status_looks_up_by_client_id_without_a_venue_id() {
        assert_eq!(order_lookup_params("BTCUSDT", "c-1", "42")[1], ("orderId", "42".to_string()));
        assert_eq!(order_lookup_params("BTCUSDT", "c-1", "")[1], ("origClientOrderId", "c-1".to_string()));
    }

    #[test]
    fn an_unknown_order_is_no_such_order() {
        assert!(matches!(lookup_error(r#"{"code":-2013,"msg":"Order does not exist."}"#.into()), BrokerError::NoSuchOrder(_)));
        assert!(matches!(cancel_error(r#"{"code":-2011,"msg":"Unknown order sent."}"#.into()), BrokerError::NoSuchOrder(_)));
        assert!(matches!(cancel_error(r#"{"code":-1021,"msg":"Timestamp outside recvWindow."}"#.into()), BrokerError::BrokerRejected(_)));
        assert!(matches!(lookup_error(r#"{"code":-1021,"msg":"Timestamp"}"#.into()), BrokerError::BrokerRejected(_)));
    }

    #[test]
    fn binance_snapshot_order_carries_created_and_update_time() {
        let body = serde_json::json!([{
            "orderId": 7, "clientOrderId": "c", "symbol": "BTCUSDT", "side": "BUY", "type": "LIMIT",
            "price": "1", "origQty": "1", "executedQty": "0", "time": 1700000001000i64, "updateTime": 1700000007000i64,
        }]);
        let o = &parse_open_order_snapshot(&body, "a")[0];
        assert_eq!(o.created_at, Utc.timestamp_millis_opt(1700000001000).single());
        assert_eq!(o.ts, Utc.timestamp_millis_opt(1700000007000).single());
    }

    /// A sell pair: a take-profit limit at 31000 and a stop-limit that triggers at 29600.
    fn oco_group() -> crate::adapter::BrokerGroup {
        let stop = BrokerOrderRequest { order_id: "o-2".into(), limit_price: Some(29500.0), stop_price: Some(29600.0), ..stop_limit_req() };
        let limit = BrokerOrderRequest { order_type: "limit".into(), limit_price: Some(31000.0), stop_price: None, ..stop_limit_req() };
        crate::adapter::BrokerGroup { kind: crate::runtime::Contingency::Oco, orders: vec![stop, limit] }
    }

    #[test]
    fn oco_params_pair_limit_maker_and_stop_loss_limit() {
        let params = oco_params(&oco_group()).unwrap();
        let get = |k: &str| params.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!((get("symbol"), get("side"), get("quantity")), (Some("BTCUSDT"), Some("SELL"), Some("0.001")));
        // A sell's take-profit is above, its stop below.
        assert_eq!((get("aboveType"), get("abovePrice"), get("aboveClientOrderId")), (Some("LIMIT_MAKER"), Some("31000"), Some("o-1")));
        assert_eq!(
            (get("belowType"), get("belowStopPrice"), get("belowPrice"), get("belowTimeInForce"), get("belowClientOrderId")),
            (Some("STOP_LOSS_LIMIT"), Some("29600"), Some("29500"), Some("GTC"), Some("o-2"))
        );
    }

    #[test]
    fn a_buy_pair_puts_the_stop_above() {
        let mut group = oco_group();
        for o in &mut group.orders {
            o.side = "buy".into();
        }
        group.orders[0].stop_price = Some(32000.0);
        group.orders[0].limit_price = Some(32100.0);
        group.orders[1].limit_price = Some(29000.0);
        let params = oco_params(&group).unwrap();
        let get = |k: &str| params.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!((get("aboveType"), get("belowType")), (Some("STOP_LOSS_LIMIT"), Some("LIMIT_MAKER")));
    }

    #[test]
    fn a_pair_that_is_not_limit_and_stop_limit_is_refused() {
        let mut group = oco_group();
        group.orders[0].order_type = "limit".into();
        assert!(matches!(oco_params(&group), Err(BrokerError::BrokerRejected(_))));
    }

    #[test]
    fn oco_ids_are_matched_by_client_order_id() {
        let saved: serde_json::Value = serde_json::from_str(include_str!("testdata/oco_order_list.json")).unwrap();
        let mut group = oco_group();
        group.orders[0].order_id = "4b6c1a52-0000-4000-8000-0000000000c2".into();
        group.orders[1].order_id = "4b6c1a52-0000-4000-8000-0000000000c1".into();
        let ids: Vec<_> = oco_ids(&group, &saved).unwrap().into_iter().map(|r| r.external_order_id).collect();
        assert_eq!(ids, ["12569138901", "12569138902"]);
        group.orders[1].order_id = "unknown".into();
        assert!(oco_ids(&group, &saved).is_err());
    }
}

#[cfg(test)]
mod close_tests {
    use super::*;
    use chrono::NaiveDate;

    /// Own-venue rule: another venue's listing of the same pair is not this exchange's to close.
    #[tokio::test]
    async fn another_venues_listing_has_no_close_here() {
        use crate::md::closes::CloseSource;
        let inst = dataprovider::InstrumentRef { id: 1, symbol: "BTCUSDT".into(), instrument_class: Some("SPOT".into()), asset_class: Some("CRYPTO".into()), venue: Some("BYBIT".into()) };
        assert_eq!(BinanceCloses::new().close(&inst, day(24)).await.unwrap(), None);
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
    }

    #[test]
    fn binance_daily_close_parses() {
        let body: serde_json::Value = serde_json::from_str(include_str!("testdata/klines_1d.json")).unwrap();
        assert_eq!(parse_daily_close(&body, day(24)).unwrap(), Some(97412.35));
        // Asked for the 23rd, Binance answered the next bar it has: not the 23rd's close.
        assert_eq!(parse_daily_close(&body, day(23)).unwrap(), None);
        assert_eq!(parse_daily_close(&serde_json::json!([]), day(24)).unwrap(), None, "no bar for the date");
        assert!(parse_daily_close(&serde_json::json!({"code": -1121, "msg": "Invalid symbol."}), day(24)).is_err());
        let url = daily_close_url("BTCUSDT", day(24));
        assert!(url.ends_with("/api/v3/klines?symbol=BTCUSDT&interval=1d&startTime=1795478400000&limit=1"), "{url}");
    }
}

#[cfg(test)]
mod bar_tests {
    use super::*;
    use crate::md::bars::{BarOrigin, BarTier};

    #[test]
    fn binance_klines_url_pages() {
        let from = 1_700_000_000_000i64;
        let to = from + 3_600_000 * 2000;
        assert_eq!(
            klines_url("BTCUSDT", BarTier::H1, from, to - 1),
            format!("https://api.binance.com/api/v3/klines?symbol=BTCUSDT&interval=1h&startTime={from}&endTime={}&limit=1000", to - 1)
        );
        assert!(klines_url("BTCUSDT", BarTier::M1, 0, 1).contains("interval=1m"));
        assert!(klines_url("BTCUSDT", BarTier::D1, 0, 1).contains("interval=1d"));
        // the next page starts one interval after the last open time
        let (_, step) = tier_interval(BarTier::H1);
        assert_eq!(from + 999 * step + step, from + 1000 * step);
    }

    #[test]
    fn binance_klines_decode() {
        let body: serde_json::Value = serde_json::from_str(include_str!("testdata/klines_1m.json")).unwrap();
        let bars = parse_klines(&body).unwrap();
        assert_eq!(bars.len(), 2);
        let b = &bars[0];
        assert_eq!(b.open_time.timestamp_millis(), 1_700_000_000_000);
        assert_eq!((b.open, b.high, b.low, b.close, b.volume), (37000.10, 37010.0, 36990.5, 37005.25, Some(12.5)));
        assert_eq!((b.origin, b.product.as_str()), (BarOrigin::Venue, "BINANCE"));
        assert!(parse_klines(&serde_json::json!({"code": -1121, "msg": "Invalid symbol."})).unwrap_err().contains("Invalid symbol"));
    }
}
