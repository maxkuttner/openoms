use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use dataprovider::InstrumentDef;
use reqwest::Client;
use serde::Serialize;
use tracing::{info, warn};

use crate::adapter::{
    BrokerAdapter, BrokerError, BrokerInstrument, BrokerOrderRequest,
    BrokerOrderResponse, InstrumentProvider,
};
use crate::venue_event::{Cursor, ExecutionSource, PullHints, PullPage, VenueFill, VenueOrderStatus, VenueOrderUpdate};
use crate::md::contracts::ListedContract;
use crate::contract::{BrokerOpenOrder, BrokerOrderOutcome, BrokerOrderState};

/// Map Alpaca's `exchange` label to the ISO 10383 MIC used by `public.venue`.
///
/// `None` means we have no MIC for that label. The caller drops the instrument and
/// names the label, rather than passing the raw string through as a venue code — a
/// passthrough only fails later, anonymously, inside the catalog's FK filter.
fn alpaca_exchange_to_mic(exchange: &str) -> Option<&'static str> {
    Some(match exchange {
        "NASDAQ" => "XNAS",
        "NYSE" => "XNYS",
        "ARCA" | "NYSEARCA" => "ARCX",
        "AMEX" => "XASE",
        "BATS" => "BATS",
        "IEX" => "IEXG",
        "OTC" => "OTCM",
        _ => return None,
    })
}

/// Read a SIP probe response. 200 = SIP allowed; only Alpaca's own
/// subscription refusal (403) means the key is on the free IEX plan; anything
/// else says nothing about the plan.
pub(crate) fn classify_sip_probe(status: u16, body: &str) -> Result<&'static str, String> {
    match status {
        200 => Ok("algo_trader_plus"),
        403 if body.to_lowercase().contains("subscription") => Ok("basic"),
        _ => Err(format!("Alpaca SIP probe inconclusive (HTTP {status}): {}", body.chars().take(200).collect::<String>())),
    }
}

#[derive(Serialize)]
struct AlpacaOrderRequest {
    client_order_id: String,
    symbol: String,
    qty: String, // Alpaca expects strings for numeric precision
    side: String,
    #[serde(rename = "type")]
    order_type: String,
    time_in_force: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_price: Option<String>,
}

/// An Alpaca API key pair.
/// Stored as `{"kind":"Alpaca", …}` (see [`crate::credentials::BrokerCredentials`]).
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct AlpacaCredentials {
    pub key: String,
    pub secret: String,
}

impl AlpacaCredentials {
    pub const KIND: &'static str = "Alpaca";
}

#[derive(Clone)]
pub struct AlpacaAdapter {
    client: Client,
    api_key: String,
    api_secret: String,
    base_url: &'static str,
}

impl AlpacaAdapter {
    pub fn new(api_key: String, api_secret: String, environment: &str) -> Self {
        let base_url = if environment == "LIVE" {
            "https://api.alpaca.markets"
        } else {
            "https://paper-api.alpaca.markets"
        };
        // Matches BinanceAdapter's client (see binance.rs): the poller now
        // calls every registered adapter in sequence, so a hung request here
        // would stall every later adapter's refresh that poll cycle.
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            client,
            api_key,
            api_secret,
            base_url,
        }
    }

    pub async fn get_order(&self, external_order_id: &str) -> Result<serde_json::Value, BrokerError> {
        self.get_order_at(&order_lookup_path("", external_order_id)).await
    }

    /// One order at `path` (see `order_lookup_path`); a 404 is `NoSuchOrder`.
    async fn get_order_at(&self, path: &str) -> Result<serde_json::Value, BrokerError> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .get(&url)
            .header("APCA-API-KEY-ID", &self.api_key)
            .header("APCA-API-SECRET-KEY", &self.api_secret)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;
        if resp.status().is_success() {
            resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))
        } else if resp.status() == reqwest::StatusCode::NOT_FOUND {
            Err(BrokerError::NoSuchOrder(resp.text().await.unwrap_or_default()))
        } else {
            Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()))
        }
    }

    /// `GET /v2/account` — the cheapest authenticated call Alpaca offers, and
    /// the credential test used by `credentials_api::test_broker`: read-only,
    /// no side effects, sub-second, and a wrong key fails it immediately.
    pub async fn get_account(&self) -> Result<serde_json::Value, BrokerError> {
        let url = format!("{}/v2/account", self.base_url);
        let resp = self.get_json(&url).send().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        if resp.status().is_success() {
            resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))
        } else {
            Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()))
        }
    }

    /// One SIP quote request against `data_base`; the raw status and body of a
    /// real HTTP response. Only transport failures are `Err`.
    pub(crate) async fn probe_sip(&self, data_base: &str) -> Result<(u16, String), String> {
        let url = format!("{data_base}/v2/stocks/SPY/quotes/latest?feed=sip");
        let resp = self.get_json(&url).send().await.map_err(|e| format!("Alpaca data API unreachable: {e}"))?;
        let status = resp.status().as_u16();
        let body = resp.text().await.map_err(|e| format!("Alpaca data API unreadable: {e}"))?;
        Ok((status, body))
    }

    fn get_json(&self, url: &str) -> reqwest::RequestBuilder {
        self.client
            .get(url)
            .header("APCA-API-KEY-ID", &self.api_key)
            .header("APCA-API-SECRET-KEY", &self.api_secret)
    }

    /// Active US-equity assets from Alpaca's catalog (`GET /v2/assets`) as canonical
    /// instrument records + routing handles. Alpaca is the source of the master
    /// instrument here: the ticker is the Symbol@Venue symbol, the exchange maps to
    /// the venue MIC, and the asset UUID is the routing native id.
    pub async fn list_equity_instruments(&self) -> Result<Vec<BrokerInstrument>, BrokerError> {
        let url = format!("{}/v2/assets?status=active&asset_class=us_equity", self.base_url);
        let resp = self.get_json(&url).send().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()));
        }
        let assets: Vec<serde_json::Value> =
            resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;

        // Exchange labels we have no MIC for. Collected as distinct values so an
        // unmapped venue is reported by name once, not buried in a skip counter.
        let mut unresolved: BTreeSet<String> = BTreeSet::new();
        let instruments: Vec<BrokerInstrument> = assets
            .iter()
            .filter_map(|a| {
                let symbol = a["symbol"].as_str()?.to_string();
                let raw_exchange = a["exchange"].as_str();
                let venue = match raw_exchange.and_then(alpaca_exchange_to_mic) {
                    Some(mic) => mic.to_string(),
                    None => {
                        unresolved.insert(raw_exchange.unwrap_or("<missing>").to_string());
                        return None;
                    }
                };
                let definition = InstrumentDef {
                    symbol: symbol.clone(),
                    venue,
                    currency: "USD".to_string(),
                    asset_class: "EQUITY".to_string(),
                    instrument_class: "SPOT".to_string(),
                    name: a["name"].as_str().map(|s| s.to_string()),
                    price_precision: 2,
                    price_increment: 0.01,
                    size_increment: if a["fractionable"].as_bool().unwrap_or(false) { 0.001 } else { 1.0 },
                    lot_size: None,
                    contract_size: 1.0,
                    native_id: a["id"].as_str().map(|s| s.to_string()), // Alpaca asset UUID
                    provider_exchange: raw_exchange.map(|s| s.to_string()),
                    derivative: None,
                };
                Some(BrokerInstrument {
                    broker_symbol: symbol,
                    broker_exchange: raw_exchange.map(|s| s.to_string()),
                    is_tradeable: a["tradable"].as_bool().unwrap_or(false),
                    min_quantity: a["min_order_size"].as_str().and_then(|s| s.parse().ok()),
                    max_quantity: None,
                    min_notional: None,
                    max_notional: None,
                    definition,
                })
            })
            .collect();

        if !unresolved.is_empty() {
            warn!(
                "alpaca: no venue MIC for exchange label(s) {unresolved:?} — {} asset(s) skipped; \
                 add the mapping in `alpaca_exchange_to_mic` or seed the venue",
                assets.len() - instruments.len()
            );
        }
        Ok(instruments)
    }

    /// Every active option contract on `underlying`, following pagination
    /// (`GET /v2/options/contracts`), as US options market contracts.
    ///
    /// `expiration_date_gte` is not a filter here — it is what makes the endpoint
    /// return the whole chain. Without it Alpaca answers with only the nearest one or
    /// two expiries and no `next_page_token`, so the pagination loop below sees a
    /// complete response and the far month/LEAPS contracts never arrive. Pinning it
    /// to today asks for everything still live.
    pub async fn list_option_contracts(&self, underlying: &str) -> Result<Vec<ListedContract>, BrokerError> {
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        let today = chrono::Utc::now().date_naive();
        loop {
            let mut url = format!(
                "{}/v2/options/contracts?status=active&limit=10000\
                 &expiration_date_gte={today}&underlying_symbols={underlying}",
                self.base_url
            );
            if let Some(tok) = &page_token {
                url.push_str("&page_token=");
                url.push_str(tok);
            }
            let resp = self.get_json(&url).send().await.map_err(|e| BrokerError::Network(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()));
            }
            let body: serde_json::Value =
                resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
            let entries = body["option_contracts"].as_array().map(Vec::as_slice).unwrap_or_default();
            out.extend(entries.iter().filter_map(|c| super::contracts::option_contract(c, underlying)));
            page_token = body["next_page_token"].as_str().map(|s| s.to_string());
            if page_token.is_none() {
                break;
            }
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl InstrumentProvider for AlpacaAdapter {
    /// US equities only: options are listed per underlying, on demand, by the
    /// contract source (see `super::contracts`).
    async fn list_instruments(&self) -> Result<Vec<BrokerInstrument>, BrokerError> {
        self.list_equity_instruments().await
    }
}

#[async_trait::async_trait]
impl BrokerAdapter for AlpacaAdapter {
    /// US options over this connection's key.
    fn contract_source(&self) -> Option<Arc<dyn crate::md::contracts::ContractSource>> {
        Some(Arc::new(super::contracts::AlpacaContracts::new(self.clone())))
    }

    fn contract_routing(&self) -> Option<Arc<dyn crate::routing::ContractRouting>> {
        Some(Arc::new(super::contracts::AlpacaContracts::new(self.clone())))
    }

    /// One `POST /v2/orders` with `order_class` bracket or oco. The reply names the child orders.
    async fn submit_group(&self, group: &crate::adapter::BrokerGroup) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
        for req in &group.orders {
            crate::adapter::refuse_flags(req, "ALPACA")?;
        }
        let body = group_body(group)?;
        let url = format!("{}/v2/orders", self.base_url);
        info!(url = %url, kind = ?group.kind, "submitting order group to Alpaca");
        let response = self
            .client
            .post(&url)
            .header("APCA-API-KEY-ID", &self.api_key)
            .header("APCA-API-SECRET-KEY", &self.api_secret)
            .json(&body)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;
        if response.status().is_success() {
            let reply: serde_json::Value = response.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
            group_ids(group, &reply)
        } else {
            let status = response.status().as_u16();
            Err(crate::adapter::http_failure(status, response.text().await.unwrap_or_default()))
        }
    }

    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        crate::adapter::refuse_legs(req, "ALPACA")?;
        crate::adapter::refuse_flags(req, "ALPACA")?;
        let url = format!("{}/v2/orders", self.base_url);

        let alpaca_order = order_body(req)?;

        info!(url = %url, symbol = %req.symbol, by_native_id = req.native_id.is_some(), "submitting order to Alpaca");

        let response = self
            .client
            .post(&url)
            .header("APCA-API-KEY-ID", &self.api_key)
            .header("APCA-API-SECRET-KEY", &self.api_secret)
            .json(&alpaca_order)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;

        if response.status().is_success() {
            let body: serde_json::Value = response
                .json()
                .await
                .map_err(|e| BrokerError::Network(e.to_string()))?;
            let external_order_id = body["id"]
                .as_str()
                .unwrap_or("")
                .to_string();
            Ok(BrokerOrderResponse { external_order_id })
        } else {
            let status = response.status().as_u16();
            let err_body = response.text().await.unwrap_or_default();
            Err(crate::adapter::http_failure(status, err_body))
        }
    }

    /// GET /v2/orders?status=open — the snapshot side of order reconciliation, every
    /// open order in one call. `client_order_id` is the UUID we sent.
    async fn open_orders(&self) -> Result<Vec<BrokerOpenOrder>, BrokerError> {
        let url = format!("{}{OPEN_ORDERS_PATH}", self.base_url);
        let resp = self.get_json(&url).send().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(BrokerError::BrokerRejected(resp.text().await.unwrap_or_default()));
        }
        let orders: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(parse_open_orders(&orders))
    }

    /// One order's current state via GET /v2/orders/{id}, normalized for the shell.
    async fn order_status(
        &self,
        client_order_id: &str,
        external_order_id: &str,
        _symbol: &str,
    ) -> Result<BrokerOrderState, BrokerError> {
        let order = self.get_order_at(&order_lookup_path(client_order_id, external_order_id)).await?;
        let executed_qty: f64 =
            order["filled_qty"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let avg_px: f64 =
            order["filled_avg_price"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let outcome = match order["status"].as_str().unwrap_or("") {
            "filled" => BrokerOrderOutcome::Filled,
            "canceled" => BrokerOrderOutcome::Canceled,
            "rejected" | "expired" => BrokerOrderOutcome::Rejected,
            _ => BrokerOrderOutcome::Working, // new / partially_filled / accepted — still live
        };
        Ok(BrokerOrderState { outcome, executed_qty, avg_px })
    }

    // Alpaca cancels by order id alone; the symbol is unused.
    async fn cancel_order(&self, external_order_id: &str, _symbol: &str) -> Result<(), BrokerError> {
        let url = format!("{}/v2/orders/{}", self.base_url, external_order_id);

        let response = self
            .client
            .delete(&url)
            .header("APCA-API-KEY-ID", &self.api_key)
            .header("APCA-API-SECRET-KEY", &self.api_secret)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;

        if response.status().is_success() || response.status().as_u16() == 204 {
            Ok(())
        } else {
            let err_body = response.text().await.unwrap_or_default();
            Err(BrokerError::BrokerRejected(err_body))
        }
    }
}

/// Every open order in one page (Alpaca's default page is 50).
pub(crate) const OPEN_ORDERS_PATH: &str = "/v2/orders?status=open&limit=500";

/// Where one order is read: by Alpaca's id when known, else by the client order
/// id we sent (an order whose routing never got recorded).
pub(crate) fn order_lookup_path(client_order_id: &str, external_order_id: &str) -> String {
    if external_order_id.is_empty() {
        format!("/v2/orders:by_client_order_id?client_order_id={client_order_id}")
    } else {
        format!("/v2/orders/{external_order_id}")
    }
}

/// The `POST /v2/orders` body. Alpaca's symbol field takes the ticker or the
/// asset id; the immutable asset id wins when there is one. A stop order has
/// `stop_price`; a stop-limit has `limit_price` as well.
fn order_body(req: &BrokerOrderRequest) -> Result<AlpacaOrderRequest, BrokerError> {
    let price = |p: Option<f64>, what: &str| {
        p.map(|p| p.to_string()).ok_or_else(|| BrokerError::BrokerRejected(format!("a {} order needs a {what}", req.order_type)))
    };
    let is_stop = matches!(req.order_type.as_str(), "stop" | "stop_limit");
    // Alpaca takes stops with day or gtc only.
    if is_stop && !matches!(req.time_in_force.to_lowercase().as_str(), "day" | "gtc") {
        return Err(BrokerError::BrokerRejected(format!(
            "Alpaca stop orders take day or gtc, not {}",
            req.time_in_force.to_lowercase()
        )));
    }
    // Alpaca crypto has market, limit and stop_limit only; its pairs read BASE/QUOTE.
    if req.order_type == "stop" && req.symbol.contains('/') {
        return Err(BrokerError::BrokerRejected("Alpaca crypto has no plain stop order; use stop_limit".into()));
    }
    let (order_type, limit_price, stop_price) = match req.order_type.as_str() {
        "market" => ("market", None, None),
        "limit" => ("limit", req.limit_price.map(|p| p.to_string()), None),
        "stop" => ("stop", None, Some(price(req.stop_price, "stop price")?)),
        "stop_limit" => ("stop_limit", Some(price(req.limit_price, "limit price")?), Some(price(req.stop_price, "stop price")?)),
        other => return Err(BrokerError::NotConfigured(format!("unsupported order type: {other}"))),
    };
    Ok(AlpacaOrderRequest {
        client_order_id: req.order_id.clone(),
        symbol: req.native_id.clone().unwrap_or_else(|| req.symbol.clone()),
        qty: req.quantity.to_string(),
        side: req.side.clone(),
        order_type: order_type.to_string(),
        time_in_force: req.time_in_force.clone(),
        limit_price,
        stop_price,
    })
}

/// The body of a bracket or OCO order.
/// A bracket is its entry with `take_profit` and `stop_loss`. An OCO is the limit order
/// with the other order as `stop_loss`.
fn group_body(group: &crate::adapter::BrokerGroup) -> Result<serde_json::Value, BrokerError> {
    use crate::runtime::Contingency;
    let (main, tp, sl) = match (group.kind, group.orders.as_slice()) {
        (Contingency::Bracket, [entry, tp, sl]) => (entry, tp, sl),
        (Contingency::Oco, [a, b]) => match (a.order_type.as_str(), b.order_type.as_str()) {
            ("limit", "stop" | "stop_limit") => (a, a, b),
            ("stop" | "stop_limit", "limit") => (b, b, a),
            _ => return Err(BrokerError::BrokerRejected("an Alpaca OCO is one limit order and one stop order".into())),
        },
        _ => return Err(BrokerError::BrokerRejected("the group does not have the orders its kind needs".into())),
    };
    let price = |p: Option<f64>| p.map(|p| p.to_string());
    let mut body = serde_json::to_value(order_body(main)?).map_err(|e| BrokerError::BrokerRejected(e.to_string()))?;
    let mut stop_loss = serde_json::json!({ "stop_price": price(sl.stop_price) });
    if sl.order_type == "stop_limit" {
        stop_loss["limit_price"] = serde_json::json!(price(sl.limit_price));
    }
    if group.kind == Contingency::Oco {
        // The venue's top order is the limit leg. Its type must stay `limit`.
        body["type"] = "limit".into();
    }
    body["order_class"] = if group.kind == Contingency::Oco { "oco" } else { "bracket" }.into();
    body["take_profit"] = serde_json::json!({ "limit_price": price(tp.limit_price) });
    body["stop_loss"] = stop_loss;
    Ok(body)
}

/// The venue ids of a group, one per order and in its order.
/// The reply is the top order with its children in `legs`. A child is told apart by its type.
fn group_ids(group: &crate::adapter::BrokerGroup, reply: &serde_json::Value) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
    use crate::runtime::Contingency;
    let lost = || BrokerError::Network(format!("Alpaca took the group but its reply does not name every order: {reply}"));
    let top = reply["id"].as_str().ok_or_else(lost)?;
    let legs = reply["legs"].as_array().map(Vec::as_slice).unwrap_or_default();
    let leg = |is_limit: bool| {
        legs.iter()
            .find(|l| (l["type"].as_str() == Some("limit")) == is_limit)
            .and_then(|l| l["id"].as_str())
            .ok_or_else(lost)
    };
    // The id of each order of the group, by the order's own type.
    let mut ids = Vec::new();
    for (i, o) in group.orders.iter().enumerate() {
        let is_limit = o.order_type == "limit";
        let id = match group.kind {
            Contingency::Bracket if i == 0 => top,
            Contingency::Bracket => leg(is_limit)?,
            // The limit order is the top one, the stop is its only leg.
            Contingency::Oco if is_limit => top,
            Contingency::Oco => leg(false)?,
        };
        ids.push(BrokerOrderResponse { external_order_id: id.to_string() });
    }
    Ok(ids)
}

/// The order type of a venue order: the types the OMS models as they are,
/// any other (a trailing stop) as unsupported.
pub(crate) fn venue_order_type(alpaca_type: &str) -> String {
    match alpaca_type {
        "market" | "limit" | "stop" | "stop_limit" => alpaca_type.into(),
        other => format!("unsupported:{other}"),
    }
}

/// `GET /v2/orders?status=open` as snapshot rows.
pub(crate) fn parse_open_orders(orders: &serde_json::Value) -> Vec<BrokerOpenOrder> {
    orders
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            Some(BrokerOpenOrder {
                client_order_id: o["client_order_id"].as_str()?.to_string(),
                venue_order_id: o["id"].as_str().unwrap_or_default().to_string(),
                symbol: o["symbol"].as_str()?.to_string(),
                executed_qty: o["filled_qty"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0),
            })
        })
        .collect()
}

/// Activities per page; Alpaca's maximum.
const ACTIVITIES_PAGE: usize = 100;

/// `GET /v2/account/activities` parameters: ascending from the cursor (the last
/// activity id, as `page_token`) when there is one, else from `since`.
/// Assumes `page_token` is exclusive (the page starts after that activity). If
/// the boundary fill were re-served it is harmless: its exec id (order id plus
/// cumulative quantity) matches the one already booked, so ingest dedups it.
pub(crate) fn activities_query(from: Option<&Cursor>, since: DateTime<Utc>) -> Vec<(&'static str, String)> {
    let mut q = vec![
        ("activity_types", "FILL".to_string()),
        ("direction", "asc".to_string()),
        ("page_size", ACTIVITIES_PAGE.to_string()),
    ];
    match from {
        Some(c) => q.push(("page_token", c.0.clone())),
        None => q.push(("after", since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))),
    }
    q
}

/// FILL activities as a pull page: the next cursor is the last activity id
/// (empty when there were none, so the caller keeps its stamp), and a full page
/// means there may be more. Rows executed before `since` are dropped on every
/// page; the cursor still moves past them. Equity fills carry no fee.
pub(crate) fn activities_page(body: &serde_json::Value, account_ref: &str, limit: usize, since: DateTime<Utc>) -> PullPage {
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok());
    let rows = body.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let next = Cursor(rows.last().and_then(|r| r["id"].as_str()).unwrap_or_default().to_string());
    let fills = rows
        .iter()
        .filter_map(|r| {
            let executed_at = r["transaction_time"].as_str().and_then(|s| s.parse::<DateTime<Utc>>().ok());
            if executed_at.is_some_and(|at| at < since) {
                return None;
            }
            let id = r["id"].as_str().unwrap_or("?");
            let skip = |field: &str| {
                warn!(activity = id, field, "Alpaca activities: FILL row skipped, required field missing or malformed");
                None
            };
            let Some(order_id) = r["order_id"].as_str().filter(|o| !o.is_empty()) else { return skip("order_id") };
            let Some(cum) = num(&r["cum_qty"]) else { return skip("cum_qty") };
            let Some(symbol) = r["symbol"].as_str() else { return skip("symbol") };
            let Some(side) = r["side"].as_str() else { return skip("side") };
            let Some(qty) = num(&r["qty"]) else { return skip("qty") };
            let Some(price) = num(&r["price"]) else { return skip("price") };
            Some(VenueFill {
                exec_id: super::fill_exec_id(order_id, cum),
                venue_order_id: order_id.to_string(),
                client_order_id: None,
                account_ref: account_ref.to_string(),
                symbol: symbol.to_string(),
                buy: side == "buy",
                qty,
                price,
                fee: None,
                executed_at,
            })
        })
        .collect();
    PullPage { fills, next, more: rows.len() >= limit }
}

/// `GET /v2/orders?status=open` as the venue's view of each open order.
pub(crate) fn parse_open_order_snapshot(orders: &serde_json::Value, account_ref: &str) -> Vec<VenueOrderUpdate> {
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok());
    orders
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let order_type = venue_order_type(o["type"].as_str().unwrap_or(""));
            Some(VenueOrderUpdate {
                venue_order_id: o["id"].as_str()?.to_string(),
                parent_venue_order_id: o["parent_order_id"].as_str().map(str::to_string),
                client_order_id: o["client_order_id"].as_str().filter(|c| !c.is_empty()).map(str::to_string),
                account_ref: account_ref.to_string(),
                symbol: o["symbol"].as_str()?.to_string(),
                buy: o["side"].as_str()? == "buy",
                limit_px: if order_type == "market" { None } else { num(&o["limit_price"]) },
                stop_px: if order_type.starts_with("stop") { num(&o["stop_price"]) } else { None },
                order_type,
                qty: num(&o["qty"])?,
                status: VenueOrderStatus::Working,
                cum_qty: num(&o["filled_qty"]).unwrap_or(0.0),
                ts: o["updated_at"].as_str().and_then(|s| s.parse().ok()),
                created_at: o["created_at"].as_str().and_then(|s| s.parse().ok()),
            })
        })
        .collect()
}

/// One Alpaca key is one account, so `account_ref` is only echoed into what is
/// returned, and there is a single scope.
#[async_trait]
impl ExecutionSource for AlpacaAdapter {
    async fn fills_since(
        &self,
        account_ref: &str,
        _scope: &str,
        from: Option<&Cursor>,
        since: DateTime<Utc>,
    ) -> Result<PullPage, BrokerError> {
        let mut url = reqwest::Url::parse(&format!("{}/v2/account/activities", self.base_url))
            .map_err(|e| BrokerError::NotConfigured(e.to_string()))?;
        url.query_pairs_mut().extend_pairs(activities_query(from, since));
        let resp = self
            .get_json(url.as_str())
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(crate::adapter::http_failure(status, resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(activities_page(&body, account_ref, ACTIVITIES_PAGE, since))
    }

    async fn open_order_snapshot(&self, account_ref: &str) -> Result<Vec<VenueOrderUpdate>, BrokerError> {
        let url = format!("{}{OPEN_ORDERS_PATH}", self.base_url);
        let resp = self.get_json(&url).send().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(crate::adapter::http_failure(status, resp.text().await.unwrap_or_default()));
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| BrokerError::Network(e.to_string()))?;
        Ok(parse_open_order_snapshot(&body, account_ref))
    }

    async fn scopes(&self, _account_ref: &str) -> Result<Vec<String>, BrokerError> {
        Ok(vec![String::new()])
    }

    fn hints(&self) -> PullHints {
        PullHints { intraday_secs: 60, max_history: None, per_symbol: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legs_on_a_single_leg_connector_are_refused() {
        let mut adapter = AlpacaAdapter::new("k".into(), "s".into(), "PAPER");
        // Nothing listens here: a request that went out would be a network error.
        adapter.base_url = "http://127.0.0.1:9";
        let req = BrokerOrderRequest {
            order_id: "o-1".into(),
            symbol: "ESZ6-ESH7".into(),
            native_id: None,
            quantity: 1.0,
            side: "buy".into(),
            order_type: "market".into(),
            time_in_force: "day".into(),
            limit_price: None,
            stop_price: None,
            external_account_ref: "acc".into(),
            legs: vec![crate::adapter::BrokerLeg { native_id: "1".into(), side: "sell".into(), ratio: 1 }],
            reduce_only: false,
            post_only: false,
        };
        let err = adapter.submit_order(&req).await.err().unwrap();
        assert!(
            matches!(err, BrokerError::BrokerRejected(ref m) if m == "multi-leg orders are not supported on ALPACA"),
            "{err}"
        );
    }

    fn stop_req(order_type: &str, limit: Option<f64>, stop: Option<f64>) -> BrokerOrderRequest {
        BrokerOrderRequest {
            order_id: "o-1".into(),
            symbol: "AAPL".into(),
            native_id: None,
            quantity: 5.0,
            side: "sell".into(),
            order_type: order_type.into(),
            time_in_force: "gtc".into(),
            limit_price: limit,
            stop_price: stop,
            external_account_ref: "acc".into(),
            legs: vec![],
            reduce_only: false,
            post_only: false,
        }
    }

    #[test]
    fn stop_request_body_has_stop_price() {
        let body = serde_json::to_value(order_body(&stop_req("stop", None, Some(185.5))).unwrap()).unwrap();
        assert_eq!((body["type"].as_str(), body["stop_price"].as_str(), body.get("limit_price")), (Some("stop"), Some("185.5"), None));
        let body = serde_json::to_value(order_body(&stop_req("stop_limit", Some(185.0), Some(185.5))).unwrap()).unwrap();
        assert_eq!((body["type"].as_str(), body["stop_price"].as_str(), body["limit_price"].as_str()), (Some("stop_limit"), Some("185.5"), Some("185")));
    }

    #[test]
    fn a_stop_needs_its_prices_and_other_types_stay_refused() {
        assert!(matches!(order_body(&stop_req("stop", None, None)), Err(BrokerError::BrokerRejected(_))));
        assert!(matches!(order_body(&stop_req("stop_limit", None, Some(1.0))), Err(BrokerError::BrokerRejected(_))));
        assert!(matches!(order_body(&stop_req("trailing_stop", None, Some(1.0))), Err(BrokerError::NotConfigured(_))));
    }

    #[test]
    fn a_stop_takes_day_or_gtc_only() {
        for tif in ["ioc", "FOK"] {
            for kind in ["stop", "stop_limit"] {
                let r = BrokerOrderRequest { time_in_force: tif.into(), ..stop_req(kind, Some(1.0), Some(2.0)) };
                assert!(matches!(order_body(&r), Err(BrokerError::BrokerRejected(m)) if m.contains("day or gtc")), "{kind} {tif}");
            }
        }
        let day = BrokerOrderRequest { time_in_force: "day".into(), ..stop_req("stop", None, Some(2.0)) };
        assert!(order_body(&day).is_ok());
    }

    #[test]
    fn a_crypto_pair_takes_no_plain_stop() {
        let crypto = BrokerOrderRequest { symbol: "BTC/USD".into(), ..stop_req("stop", None, Some(2.0)) };
        assert!(matches!(order_body(&crypto), Err(BrokerError::BrokerRejected(m)) if m.contains("crypto")));
        let limit = BrokerOrderRequest { symbol: "BTC/USD".into(), ..stop_req("stop_limit", Some(1.0), Some(2.0)) };
        assert!(order_body(&limit).is_ok());
    }

    #[test]
    fn a_trailing_stop_is_an_unsupported_type() {
        let body = serde_json::json!([{ "id": "o1", "client_order_id": "c", "symbol": "AAPL", "side": "sell",
            "type": "trailing_stop", "qty": "5", "filled_qty": "0", "stop_price": "99" }]);
        let o = &parse_open_order_snapshot(&body, "a")[0];
        assert_eq!((o.order_type.as_str(), o.stop_px), ("unsupported:trailing_stop", None));
    }

    #[test]
    fn open_stop_order_parses_back_to_stop() {
        let body: serde_json::Value = serde_json::from_str(include_str!("testdata/order_stop.json")).unwrap();
        let rows = parse_open_order_snapshot(&body, "a");
        let got: Vec<_> = rows.iter().map(|o| (o.order_type.as_str(), o.limit_px, o.stop_px)).collect();
        assert_eq!(got, vec![("stop", None, Some(185.5)), ("stop_limit", Some(185.0), Some(185.5))]);
    }

    #[test]
    fn the_open_orders_snapshot_asks_for_every_open_order() {
        assert!(OPEN_ORDERS_PATH.contains("limit=500"));
    }

    #[test]
    fn open_orders_carry_the_venue_order_id() {
        let body = serde_json::json!([{ "id": "v-1", "client_order_id": "c-1", "symbol": "AAPL", "filled_qty": "0" }]);
        assert_eq!(parse_open_orders(&body)[0].venue_order_id, "v-1");
    }

    #[test]
    fn order_status_looks_up_by_client_id_without_a_venue_id() {
        assert_eq!(order_lookup_path("c-1", "v-1"), "/v2/orders/v-1");
        assert_eq!(order_lookup_path("c-1", ""), "/v2/orders:by_client_order_id?client_order_id=c-1");
    }

    /// Every exchange label Alpaca actually returns must map. If this fails, the
    /// catalog silently loses that venue's whole listing.
    #[test]
    fn maps_every_live_alpaca_exchange() {
        for label in ["NASDAQ", "NYSE", "ARCA", "AMEX", "BATS", "IEX", "OTC"] {
            assert!(
                alpaca_exchange_to_mic(label).is_some(),
                "no MIC for live Alpaca exchange {label:?}"
            );
        }
    }

    #[test]
    fn maps_to_iso_mics() {
        assert_eq!(alpaca_exchange_to_mic("NASDAQ"), Some("XNAS"));
        assert_eq!(alpaca_exchange_to_mic("NYSEARCA"), Some("ARCX"));
        assert_eq!(alpaca_exchange_to_mic("ARCA"), Some("ARCX"));
    }

    /// An unknown label is declined, not passed through. The old behaviour returned
    /// it verbatim, which then failed the venue FK anonymously inside the catalog.
    #[test]
    fn declines_unknown_exchange() {
        assert_eq!(alpaca_exchange_to_mic("MOONBASE"), None);
        assert_eq!(alpaca_exchange_to_mic(""), None);
    }

    /// A MIC is not an Alpaca label — it is declined too. Guards against assuming
    /// the passthrough was load-bearing for already-MIC inputs.
    #[test]
    fn declines_a_bare_mic() {
        assert_eq!(alpaca_exchange_to_mic("XNAS"), None);
    }

    #[test]
    fn activities_page_maps_and_cursors() {
        let body = serde_json::json!([
            { "id": "20261118143000000::a", "activity_type": "FILL", "transaction_time": "2026-11-18T14:30:00.5Z", "type": "fill",
              "price": "101.5", "qty": "2", "side": "buy", "symbol": "AAPL", "order_id": "ord-1", "cum_qty": "2" },
            { "id": "20261118143100000::b", "activity_type": "FILL", "transaction_time": "2026-11-18T14:31:00Z", "type": "partial_fill",
              "price": "50", "qty": "1", "side": "sell", "symbol": "MSFT", "order_id": "ord-2", "cum_qty": "1" },
        ]);
        let page = activities_page(&body, "", 2, chrono::DateTime::<chrono::Utc>::MIN_UTC);
        assert_eq!(page.fills.len(), 2);
        let f = &page.fills[0];
        assert_eq!((f.exec_id.as_str(), f.venue_order_id.as_str(), f.symbol.as_str(), f.buy, f.qty, f.price), ("ord-1:2", "ord-1", "AAPL", true, 2.0, 101.5));
        assert_eq!((f.fee.clone(), f.client_order_id.clone()), (None, None));
        assert!(!page.fills[1].buy);
        assert_eq!(page.next, Cursor("20261118143100000::b".into()));
        assert!(page.more, "a full page asks for the next");
        assert!(!activities_page(&body, "", 3, chrono::DateTime::<chrono::Utc>::MIN_UTC).more);
        // since drops older rows but the cursor still moves past them.
        let since = "2026-11-18T14:30:30Z".parse().unwrap();
        let late = activities_page(&body, "", 100, since);
        assert_eq!(late.fills.len(), 1);
        assert_eq!(late.next, Cursor("20261118143100000::b".into()));
        // An empty page gives no cursor, so the reconciler keeps its stamp.
        let empty = activities_page(&serde_json::json!([]), "", 100, since);
        assert!(empty.fills.is_empty() && empty.next == Cursor(String::new()) && !empty.more);
    }

    #[test]
    fn pull_row_missing_order_id_is_skipped_with_a_warning() {
        let body = serde_json::json!([
            { "id": "a1", "order_id": "", "cum_qty": "1", "qty": "1", "price": "10", "side": "buy", "symbol": "AAPL" },
            { "id": "a2", "cum_qty": "1", "qty": "1", "price": "10", "side": "buy", "symbol": "AAPL" },
            { "id": "a3", "order_id": "o", "cum_qty": "1", "qty": "1", "price": "10", "side": "buy", "symbol": "AAPL" },
        ]);
        let page = activities_page(&body, "", 100, chrono::DateTime::<chrono::Utc>::MIN_UTC);
        assert_eq!(page.fills.len(), 1);
        assert_eq!(page.fills[0].exec_id, "o:1");
        assert_eq!(page.next, Cursor("a3".into()));
    }

    #[test]
    fn activities_query_resumes_from_the_cursor_else_from_since() {
        let since = "2026-11-18T14:30:30Z".parse().unwrap();
        let first = activities_query(None, since);
        assert!(first.contains(&("after", "2026-11-18T14:30:30Z".to_string())) && !first.iter().any(|(k, _)| *k == "page_token"));
        let resumed = activities_query(Some(&Cursor("id-9".into())), since);
        assert!(resumed.contains(&("page_token", "id-9".to_string())) && !resumed.iter().any(|(k, _)| *k == "after"));
        assert!(resumed.contains(&("direction", "asc".to_string())));
    }

    #[test]
    fn open_orders_snapshot_rows_are_working_updates() {
        let body = serde_json::json!([{ "id": "o1", "client_order_id": "c1", "symbol": "AAPL", "side": "buy", "type": "limit",
            "qty": "5", "filled_qty": "1", "limit_price": "100" }]);
        let rows = parse_open_order_snapshot(&body, "");
        assert_eq!((rows[0].venue_order_id.as_str(), rows[0].cum_qty, rows[0].qty, rows[0].limit_px), ("o1", 1.0, 5.0, Some(100.0)));
        assert_eq!(ExecutionSource::hints(&AlpacaAdapter::new("k".into(), "s".into(), "PAPER")), PullHints { intraday_secs: 60, max_history: None, per_symbol: false });
    }

    #[test]
    fn alpaca_snapshot_order_carries_created_and_update_time() {
        let body = serde_json::json!([{
            "id": "o1", "client_order_id": "c", "symbol": "AAPL", "side": "buy", "type": "limit", "qty": "5",
            "limit_price": "1", "filled_qty": "0", "created_at": "2026-11-18T14:00:00Z", "updated_at": "2026-11-18T14:05:00Z",
        }]);
        let o = &parse_open_order_snapshot(&body, "a")[0];
        assert_eq!(o.created_at, Some("2026-11-18T14:00:00Z".parse().unwrap()));
        assert_eq!(o.ts, Some("2026-11-18T14:05:00Z".parse().unwrap()));
    }

    fn bracket_group() -> crate::adapter::BrokerGroup {
        let entry = BrokerOrderRequest { side: "buy".into(), limit_price: Some(190.0), ..stop_req("limit", Some(190.0), None) };
        let tp = BrokerOrderRequest { order_id: "o-tp".into(), ..stop_req("limit", Some(200.0), None) };
        let sl = BrokerOrderRequest { order_id: "o-sl".into(), ..stop_req("stop", None, Some(180.0)) };
        crate::adapter::BrokerGroup { kind: crate::runtime::Contingency::Bracket, orders: vec![entry, tp, sl] }
    }

    fn saved(name: &str) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(include_str!("testdata/order_bracket.json")).unwrap()[name].clone()
    }

    #[test]
    fn bracket_body_has_take_profit_and_stop_loss() {
        let body = group_body(&bracket_group()).unwrap();
        assert_eq!(body["order_class"], "bracket");
        assert_eq!((body["type"].as_str(), body["limit_price"].as_str(), body["client_order_id"].as_str()), (Some("limit"), Some("190"), Some("o-1")));
        assert_eq!(body["take_profit"], serde_json::json!({ "limit_price": "200" }));
        assert_eq!(body["stop_loss"], serde_json::json!({ "stop_price": "180" }));
        let mut group = bracket_group();
        group.orders[2] = BrokerOrderRequest { limit_price: Some(179.5), ..stop_req("stop_limit", Some(179.5), Some(180.0)) };
        let body = group_body(&group).unwrap();
        assert_eq!(body["stop_loss"], serde_json::json!({ "stop_price": "180", "limit_price": "179.5" }));
    }

    #[test]
    fn oco_body_is_the_limit_leg_with_the_stop_as_stop_loss() {
        let limit = stop_req("limit", Some(200.0), None);
        let stop = BrokerOrderRequest { order_id: "o-2".into(), ..stop_req("stop", None, Some(180.0)) };
        // The stop may come first: the body is the same.
        let group = crate::adapter::BrokerGroup { kind: crate::runtime::Contingency::Oco, orders: vec![stop, limit] };
        let body = group_body(&group).unwrap();
        assert_eq!(body["order_class"], "oco");
        assert_eq!((body["type"].as_str(), body["client_order_id"].as_str()), (Some("limit"), Some("o-1")));
        assert_eq!(body["take_profit"], serde_json::json!({ "limit_price": "200" }));
        assert_eq!(body["stop_loss"], serde_json::json!({ "stop_price": "180" }));
        assert!(body.get("stop_price").is_none());
    }

    #[test]
    fn a_pair_without_one_limit_and_one_stop_is_refused() {
        let group = crate::adapter::BrokerGroup {
            kind: crate::runtime::Contingency::Oco,
            orders: vec![stop_req("limit", Some(1.0), None), stop_req("limit", Some(2.0), None)],
        };
        assert!(matches!(group_body(&group), Err(BrokerError::BrokerRejected(_))));
    }

    #[test]
    fn bracket_ids_come_from_the_parent_and_its_legs_by_type() {
        let ids: Vec<_> = group_ids(&bracket_group(), &saved("bracket")).unwrap().into_iter().map(|r| r.external_order_id).collect();
        assert_eq!(ids, ["a1b2c3d4-0000-4000-8000-000000000001", "a1b2c3d4-0000-4000-8000-000000000002", "a1b2c3d4-0000-4000-8000-000000000003"]);
    }

    #[test]
    fn oco_ids_follow_the_order_of_the_group() {
        let limit = stop_req("limit", Some(200.0), None);
        let stop = stop_req("stop", None, Some(180.0));
        let group = crate::adapter::BrokerGroup { kind: crate::runtime::Contingency::Oco, orders: vec![stop, limit] };
        let ids: Vec<_> = group_ids(&group, &saved("oco")).unwrap().into_iter().map(|r| r.external_order_id).collect();
        assert_eq!(ids, ["b1b2c3d4-0000-4000-8000-000000000002", "b1b2c3d4-0000-4000-8000-000000000001"]);
    }

    #[test]
    fn a_reply_without_its_legs_is_an_error() {
        let mut body = saved("bracket");
        body["legs"] = serde_json::json!([]);
        assert!(group_ids(&bracket_group(), &body).is_err());
    }

    #[test]
    fn an_open_leg_names_its_parent() {
        let body: serde_json::Value = serde_json::from_str(include_str!("testdata/open_orders_bracket_leg.json")).unwrap();
        let got = parse_open_order_snapshot(&body, "acc");
        let seen: Vec<_> = got.iter().map(|o| (o.venue_order_id.as_str(), o.parent_venue_order_id.as_deref(), o.order_type.as_str())).collect();
        assert_eq!(seen, vec![
            ("a1b2c3d4-0000-4000-8000-000000000001", None, "limit"),
            ("a1b2c3d4-0000-4000-8000-000000000002", Some("a1b2c3d4-0000-4000-8000-000000000001"), "limit"),
            ("a1b2c3d4-0000-4000-8000-000000000003", Some("a1b2c3d4-0000-4000-8000-000000000001"), "stop"),
        ]);
    }
}
