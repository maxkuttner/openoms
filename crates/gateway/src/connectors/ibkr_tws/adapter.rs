//! Orders, cancels, order lookups and previous closes over the TWS API.
//!
//! The adapter exists before IB Gateway is up: the supervisor (see
//! [`super::stream`]) swaps a connected client into its [`ClientSlot`], and
//! every call made while the slot is empty or the client is disconnected is a
//! transient `BrokerError::Network`, never queued.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, Utc};
use tracing::{debug, info, warn};

use crate::adapter::{BrokerAdapter, BrokerError, BrokerGroup, BrokerOrderRequest, BrokerOrderResponse};
use crate::runtime::Contingency;
use crate::contract::{BrokerOpenOrder, BrokerOrderOutcome, BrokerOrderState};
use crate::venue_event::{Cursor, ExecutionSource, PullHints, PullPage, VenueFill, VenueOrderStatus, VenueOrderUpdate};

use super::client::{pick_local, ContractQuery, OrderKind, SecType, Side, Tif, TwsClient, TwsContract, TwsError, TwsEvent, TwsExecution, TwsLeg, TwsLink, TwsOrder, TwsOrderState};

/// How far back `reqExecutions` reaches.
const MAX_HISTORY_DAYS: i64 = 7;

/// The connected client, once there is one.
pub type ClientSlot = Arc<RwLock<Option<Arc<dyn TwsClient>>>>;

const RECONNECTING: &str = "IBKR gateway reconnecting; retry";

/// How an IB error code reads for an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Reject,
    Transient,
    NoSuchOrder,
    Info,
}

/// IB error codes: below 2000 are errors, 2000 and up are notices.
pub fn map_error(code: i32, _msg: &str) -> ErrorClass {
    match code {
        201 => ErrorClass::Reject,
        202 => ErrorClass::Info, // order cancelled; the status update books it
        135 | 10147 | 10148 => ErrorClass::NoSuchOrder,
        1100 | 1101 | 1102 | 2110 | 504 => ErrorClass::Transient,
        2104 | 2106 | 2158 => ErrorClass::Info,
        c if c < 2000 => ErrorClass::Reject,
        _ => ErrorClass::Info,
    }
}

fn broker_error(e: TwsError) -> BrokerError {
    match e {
        TwsError::NotConnected => BrokerError::Network(RECONNECTING.into()),
        TwsError::Api { code, message } => match map_error(code, &message) {
            ErrorClass::NoSuchOrder => BrokerError::NoSuchOrder(format!("IB error {code}: {message}")),
            ErrorClass::Reject => BrokerError::BrokerRejected(format!("IB error {code}: {message}")),
            // A notice says nothing about the order's fate: unknown, so recon settles it.
            ErrorClass::Transient | ErrorClass::Info => BrokerError::Network(format!("IB error {code}: {message}")),
        },
        // Timeouts and decode failures say nothing about whether IB took the request.
        TwsError::Other(m) => BrokerError::Network(m),
        e @ TwsError::ClientIdInUse(_) => BrokerError::Network(e.to_string()),
    }
}

/// How IB's order status string ends (or doesn't) an order.
pub(crate) fn outcome(status: &str) -> BrokerOrderOutcome {
    match status {
        "Filled" => BrokerOrderOutcome::Filled,
        "Cancelled" | "ApiCancelled" => BrokerOrderOutcome::Canceled,
        "Inactive" => BrokerOrderOutcome::Rejected,
        _ => BrokerOrderOutcome::Working,
    }
}

pub struct IbkrTwsAdapter {
    client: ClientSlot,
    /// Contract details per conId: routing facts don't change intraday.
    contracts: Mutex<HashMap<i64, TwsContract>>,
    /// IBKR order id -> OMS order id (the order ref), for events that carry only the id.
    refs: Mutex<HashMap<i32, String>>,
    /// IBKR ids whose reject `submit_order` already returned: the streamed copy is not booked again.
    rejected_on_submit: Mutex<HashSet<i32>>,
    /// Orders this adapter placed, as an order state, for a reject that
    /// arrives before IBKR reports the order back.
    placed: Mutex<HashMap<i32, VenueOrderUpdate>>,
    /// Exec bases whose changed correction was already warned about; repeat pulls only debug-log it.
    warned_corrections: Mutex<HashSet<String>>,
}

impl IbkrTwsAdapter {
    pub fn new(client: ClientSlot) -> Self {
        Self {
            client,
            contracts: Mutex::default(),
            refs: Mutex::default(),
            rejected_on_submit: Mutex::default(),
            placed: Mutex::default(),
            warned_corrections: Mutex::default(),
        }
    }

    /// The connected client, or the transient error to return.
    fn client(&self) -> Result<Arc<dyn TwsClient>, BrokerError> {
        let c = self.client.read().unwrap().clone();
        match c {
            Some(c) if c.connected() => Ok(c),
            _ => Err(BrokerError::Network(RECONNECTING.into())),
        }
    }

    /// The OMS order id for an IBKR order id, when known.
    pub fn order_ref(&self, order_id: i32) -> Option<String> {
        self.refs.lock().unwrap().get(&order_id).cloned()
    }

    /// The client order id an IBKR event names: its order ref (an OMS order's
    /// UUID, or whatever another client set), else the ref learned for the id.
    pub(crate) fn client_ref(&self, order_id: i32, order_ref: &str) -> Option<String> {
        if !order_ref.is_empty() {
            return Some(order_ref.to_string());
        }
        self.order_ref(order_id).filter(|r| !r.is_empty())
    }

    /// The order state of an order this adapter placed.
    pub(crate) fn placed(&self, order_id: i32) -> Option<VenueOrderUpdate> {
        self.placed.lock().unwrap().get(&order_id).cloned()
    }

    pub(crate) fn rejected_on_submit(&self, order_id: i32) -> bool {
        self.rejected_on_submit.lock().unwrap().contains(&order_id)
    }

    /// Records IBKR id -> OMS id pairs from an order listing.
    pub(crate) fn learn(&self, orders: &[(i32, String, TwsOrderState)]) {
        let mut refs = self.refs.lock().unwrap();
        for (id, r, _) in orders {
            if !r.is_empty() {
                refs.insert(*id, r.clone());
            }
        }
    }

    async fn contract(&self, client: &dyn TwsClient, con_id: i64) -> Result<TwsContract, BrokerError> {
        if let Some(c) = self.contracts.lock().unwrap().get(&con_id) {
            return Ok(c.clone());
        }
        // No security type: IBKR matches every field set, and this may be a future.
        let q = ContractQuery { con_id: Some(con_id), sec_type: None, ..ContractQuery::default() };
        let found = client.contract_details(&q).await.map_err(broker_error)?;
        let c = found
            .into_iter()
            .find(|c| c.con_id == con_id)
            .ok_or_else(|| BrokerError::BrokerRejected(format!("IBKR knows no contract {con_id}")))?;
        self.contracts.lock().unwrap().insert(con_id, c.clone());
        Ok(c)
    }

    /// Records the order as placed (for a reject that beats IBKR's own report)
    /// and sends it.
    async fn place(&self, client: &dyn TwsClient, order: TwsOrder, symbol: String) -> Result<BrokerOrderResponse, BrokerError> {
        let order_id = order.order_id;
        self.refs.lock().unwrap().insert(order_id, order.order_ref.clone());
        let state = TwsOrderState {
            status: "PendingSubmit".into(),
            filled: 0.0,
            remaining: order.qty,
            avg_fill_price: 0.0,
            symbol,
            perm_id: 0,
            order: order.clone(),
        };
        let mut placed = order_update(order_id, &state);
        placed.client_order_id = Some(order.order_ref.clone());
        self.placed.lock().unwrap().insert(order_id, placed);
        info!(order_id, con_id = order.con_id, sec_type = order.sec_type.as_ibkr(), legs = order.legs.len(), order_ref = %order.order_ref, "placing IBKR order");
        client.place(&order).await.map_err(|e| {
            let e = broker_error(e);
            if matches!(e, BrokerError::BrokerRejected(_)) {
                self.rejected_on_submit.lock().unwrap().insert(order_id);
            }
            e
        })?;
        Ok(BrokerOrderResponse { external_order_id: order_id.to_string() })
    }

    fn con_id(req: &BrokerOrderRequest) -> Result<i64, BrokerError> {
        req.native_id
            .as_deref()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| BrokerError::BrokerRejected("instrument has no IBKR conId; import it first".into()))
    }

    /// The TWS order for a single-instrument request, with a fresh order id.
    async fn build(&self, client: &dyn TwsClient, req: &BrokerOrderRequest, con_id: i64) -> Result<TwsOrder, BrokerError> {
        let (action, order_type, tif) = (parse_side(&req.side)?, parse_kind(req)?, parse_tif(&req.time_in_force)?);
        let contract = self.contract(client, con_id).await?;
        let order_id = client.next_order_id().await.map_err(broker_error)?;
        Ok(TwsOrder {
            order_id,
            con_id,
            symbol: contract.symbol.clone(),
            exchange: if contract.sec_type == SecType::Stk { "SMART".into() } else { contract.exchange.clone() },
            primary_exchange: contract.primary_exchange.clone(),
            currency: contract.currency.clone(),
            action,
            qty: req.quantity,
            order_type,
            tif,
            order_ref: req.order_id.clone(),
            account: req.external_account_ref.clone(),
            sec_type: contract.sec_type,
            legs: vec![],
            link: Default::default(),
        })
    }

    /// A multi-leg order (a futures roll) as ONE IBKR BAG order: two combo legs
    /// by conId on the legs' exchange, the OMS parent id as the order ref, so it
    /// trades as the exchange-listed spread rather than two legged orders.
    ///
    /// Side convention: the BAG's action is always BUY and each leg carries its
    /// own direction (a long roll: SELL the near leg, BUY the far). The CME
    /// "buy the spread = buy near / sell far" convention never comes into it.
    /// The limit is the parent's net price as entered (buy-leg price minus
    /// sell-leg price, a net debit; zero or negative is a credit) and is passed
    /// through unchanged: it is exactly the price of buying this combo.
    async fn submit_bag(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        if parse_side(&req.side)? != Side::Buy {
            return Err(BrokerError::BrokerRejected(
                "a multi-leg order is sent as BUY with directional legs; a SELL combo is not supported".into(),
            ));
        }
        let mut legs = Vec::with_capacity(req.legs.len());
        for l in &req.legs {
            let con_id: i64 = l
                .native_id
                .parse()
                .map_err(|_| BrokerError::BrokerRejected(format!("leg {:?} has no IBKR conId; import it first", l.native_id)))?;
            let ratio = i32::try_from(l.ratio)
                .ok()
                .filter(|r| *r > 0)
                .ok_or_else(|| BrokerError::BrokerRejected(format!("leg {con_id}: ratio must be at least 1")))?;
            legs.push(TwsLeg { con_id, ratio, buy: parse_side(&l.side)? == Side::Buy });
        }
        let (order_type, tif) = (parse_kind(req)?, parse_tif(&req.time_in_force)?);
        let client = self.client()?;
        // The legs' contracts: they name the combo's root, currency and exchange.
        let mut contracts = Vec::with_capacity(legs.len());
        for l in &legs {
            contracts.push(self.contract(client.as_ref(), l.con_id).await?);
        }
        let first = &contracts[0];
        if contracts.iter().any(|c| c.symbol != first.symbol || c.exchange != first.exchange || c.currency != first.currency) {
            return Err(BrokerError::BrokerRejected(
                "the legs of a combo must share one root, exchange and currency".into(),
            ));
        }
        let order_id = client.next_order_id().await.map_err(broker_error)?;
        let order = TwsOrder {
            order_id,
            con_id: 0,
            symbol: first.symbol.clone(),
            exchange: first.exchange.clone(),
            primary_exchange: String::new(),
            currency: first.currency.clone(),
            action: Side::Buy,
            qty: req.quantity,
            order_type,
            tif,
            order_ref: req.order_id.clone(),
            account: req.external_account_ref.clone(),
            sec_type: SecType::Bag,
            legs,
            link: Default::default(),
        };
        let symbol = first.symbol.clone();
        self.place(client.as_ref(), order, symbol).await
    }

    /// Every order IB reports, working ones first.
    async fn all_orders(&self, client: &dyn TwsClient) -> Result<Vec<(i32, String, TwsOrderState)>, BrokerError> {
        let mut all = client.open_orders().await.map_err(broker_error)?;
        all.extend(client.completed_orders().await.map_err(broker_error)?);
        self.learn(&all);
        Ok(all)
    }

}

fn parse_side(s: &str) -> Result<Side, BrokerError> {
    match s.to_ascii_lowercase().as_str() {
        "buy" => Ok(Side::Buy),
        "sell" => Ok(Side::Sell),
        other => Err(BrokerError::BrokerRejected(format!("unsupported side: {other}"))),
    }
}

fn parse_tif(s: &str) -> Result<Tif, BrokerError> {
    match s.to_ascii_lowercase().as_str() {
        "day" => Ok(Tif::Day),
        "gtc" => Ok(Tif::Gtc),
        other => Err(BrokerError::BrokerRejected(format!("unsupported time in force for IBKR: {other}"))),
    }
}

fn parse_kind(req: &BrokerOrderRequest) -> Result<OrderKind, BrokerError> {
    match (req.order_type.as_str(), req.limit_price) {
        ("market", _) => Ok(OrderKind::Mkt),
        ("limit", Some(px)) => Ok(OrderKind::Lmt(px)),
        ("limit", None) => Err(BrokerError::BrokerRejected("a limit order needs a limit price".into())),
        ("stop", _) => match req.stop_price {
            Some(stop) => Ok(OrderKind::Stp(stop)),
            None => Err(BrokerError::BrokerRejected("a stop order needs a stop price".into())),
        },
        ("stop_limit", Some(limit)) => match req.stop_price {
            Some(stop) => Ok(OrderKind::StpLmt { stop, limit }),
            None => Err(BrokerError::BrokerRejected("a stop-limit order needs a stop price".into())),
        },
        ("stop_limit", None) => Err(BrokerError::BrokerRejected("a stop-limit order needs a limit price".into())),
        (other, _) => Err(BrokerError::NotConfigured(format!("unsupported order type: {other}"))),
    }
}

#[async_trait::async_trait]
impl BrokerAdapter for IbkrTwsAdapter {
    /// US options and exchange futures, over whichever IBKR session is up.
    fn contract_source(&self) -> Option<Arc<dyn crate::md::contracts::ContractSource>> {
        Some(Arc::new(super::contracts::IbkrContracts::process_wide()))
    }

    fn contract_routing(&self) -> Option<Arc<dyn crate::routing::ContractRouting>> {
        Some(Arc::new(super::contracts::IbkrContracts::process_wide()))
    }

    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        crate::adapter::refuse_flags(req, "IBKR_TWS")?;
        if !req.legs.is_empty() {
            return self.submit_bag(req).await;
        }
        let con_id: i64 = req
            .native_id
            .as_deref()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| BrokerError::BrokerRejected("instrument has no IBKR conId; import it first".into()))?;
        let client = self.client()?;
        let order = self.build(client.as_ref(), req, con_id).await?;
        let symbol = order.symbol.clone();
        self.place(client.as_ref(), order, symbol).await
    }

    /// A bracket or OCO group as separate TWS orders that IBKR links.
    /// Bracket children name the entry as `parentId`. An OCO pair shares one OCA group, cancel with block.
    /// Every order is built before any is sent, and only the last one transmits.
    async fn submit_group(&self, group: &BrokerGroup) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
        let client = self.client()?;
        let mut orders = Vec::with_capacity(group.orders.len());
        for req in &group.orders {
            crate::adapter::refuse_flags(req, "IBKR_TWS")?;
            let con_id = Self::con_id(req)?;
            orders.push(self.build(client.as_ref(), req, con_id).await?);
        }
        let entry_id = orders[0].order_id;
        let oca = format!("oms-{}", group.orders[0].order_id);
        let last = orders.len() - 1;
        for (i, order) in orders.iter_mut().enumerate() {
            order.link = TwsLink {
                parent_id: if group.kind == Contingency::Bracket && i > 0 { entry_id } else { 0 },
                oca_group: (group.kind == Contingency::Oco).then(|| oca.clone()),
                hold: i != last,
            };
        }
        let mut sent = Vec::with_capacity(orders.len());
        for order in orders {
            let id = order.order_id;
            let symbol = order.symbol.clone();
            match self.place(client.as_ref(), order, symbol).await {
                Ok(resp) => sent.push((id, resp)),
                Err(e) => {
                    // The earlier orders were held, not transmitted. Take them back.
                    for (id, _) in &sent {
                        let _ = client.cancel(*id).await;
                    }
                    return Err(e);
                }
            }
        }
        Ok(sent.into_iter().map(|(_, r)| r).collect())
    }

    /// The id is an OMS order's API order id, or (adopted / from the stream)
    /// an IBKR permId. It is resolved to an orderId this client may cancel
    /// first; an unresolved permId is never sent as an orderId.
    async fn cancel_order(&self, external_order_id: &str, _symbol: &str) -> Result<(), BrokerError> {
        let client = self.client()?;
        let open = client.open_orders().await.map_err(broker_error)?;
        self.learn(&open);
        let by_perm = external_order_id
            .parse::<i64>()
            .ok()
            .and_then(|p| open.iter().find(|(_, _, s)| s.perm_id != 0 && s.perm_id == p))
            .map(|(id, _, _)| *id);
        let own = || external_order_id.parse::<i32>().ok().filter(|id| self.order_ref(*id).is_some() || self.placed(*id).is_some());
        let id = by_perm.or_else(own).ok_or_else(|| {
            BrokerError::NoSuchOrder(format!(
                "IBKR order {external_order_id} is not an open order this API client can cancel \
                 (orders of other API clients cannot be cancelled by the OMS)"
            ))
        })?;
        client.cancel(id).await.map_err(broker_error)
    }

    async fn open_orders(&self) -> Result<Vec<BrokerOpenOrder>, BrokerError> {
        let client = self.client()?;
        let open = client.open_orders().await.map_err(broker_error)?;
        self.learn(&open);
        Ok(open
            .into_iter()
            .filter_map(|(id, r, s)| {
                let client_order_id = if r.is_empty() { self.order_ref(id)? } else { r };
                Some(BrokerOpenOrder {
                    client_order_id,
                    venue_order_id: id.to_string(),
                    symbol: s.symbol,
                    executed_qty: s.filled,
                })
            })
            .collect())
    }

    async fn order_status(&self, client_order_id: &str, external_order_id: &str, _symbol: &str) -> Result<BrokerOrderState, BrokerError> {
        let client = self.client()?;
        let all = self.all_orders(client.as_ref()).await?;
        let by_ref = all.iter().find(|(_, r, _)| !client_order_id.is_empty() && r == client_order_id);
        // An adopted order's id is IBKR's permId; an OMS order's the API order id.
        let by_perm = || external_order_id.parse::<i64>().ok().and_then(|p| all.iter().find(|(_, _, s)| s.perm_id != 0 && s.perm_id == p));
        let by_id = || external_order_id.parse::<i32>().ok().and_then(|id| all.iter().find(|(i, _, _)| *i == id));
        let (_, _, s) = by_ref
            .or_else(by_perm)
            .or_else(by_id)
            .ok_or_else(|| BrokerError::NoSuchOrder(format!("IBKR has no order {client_order_id} / {external_order_id}")))?;
        Ok(BrokerOrderState { outcome: outcome(&s.status), executed_qty: s.filled, avg_px: s.avg_fill_price })
    }
}

/// `<base>.NN` -> `<base>`; IBKR revises a fill by bumping the last segment.
pub(crate) fn exec_base(exec_id: &str) -> &str {
    exec_id.rsplit_once('.').map_or(exec_id, |(base, _)| base)
}

/// The `.NN` revision of an exec id (hex), 0 without one.
fn exec_rev(exec_id: &str) -> u64 {
    exec_id.rsplit_once('.').and_then(|(_, r)| u64::from_str_radix(r, 16).ok()).unwrap_or(0)
}

/// IBKR's permId when known (stable across client ids), else the API order id.
fn venue_order_id(perm_id: i64, order_id: i32) -> String {
    if perm_id != 0 { perm_id.to_string() } else { order_id.to_string() }
}

/// A commission as a fee: `None` for TWS's "no figure yet" (`f64::MAX`) and for zero.
pub(crate) fn commission_fee(amount: f64, currency: String) -> Option<(f64, String)> {
    (amount != 0.0 && amount.is_finite() && amount.abs() < 1e300).then_some((amount, currency))
}

/// What to say when a corrected execution changes a fill already booked
/// (amending it is out of scope); `None` when qty and price agree.
pub(crate) fn correction_warning(base: &str, booked: (f64, f64), corrected: (f64, f64)) -> Option<String> {
    let differs = |a: f64, b: f64| (a - b).abs() > 1e-9;
    (differs(booked.0, corrected.0) || differs(booked.1, corrected.1)).then(|| {
        format!(
            "IBKR corrected execution {base}: qty {} -> {}, price {} -> {}; the booked fill is NOT amended",
            booked.0, corrected.0, booked.1, corrected.1
        )
    })
}

/// One execution as a fill under its exec base id, or the field it lacks.
pub(crate) fn fill_from_exec(e: &TwsExecution, client_order_id: Option<String>) -> Result<VenueFill, &'static str> {
    let missing = if e.exec_id.is_empty() {
        Some("execId")
    } else if e.account.is_empty() {
        Some("acctNumber")
    } else if e.symbol.is_empty() {
        Some("symbol")
    } else if !(e.qty.is_finite() && e.qty > 0.0) {
        Some("shares")
    } else if !(e.price.is_finite() && e.price > 0.0) {
        Some("price")
    } else {
        None
    };
    if let Some(m) = missing {
        return Err(m);
    }
    Ok(VenueFill {
        exec_id: exec_base(&e.exec_id).to_string(),
        venue_order_id: venue_order_id(e.perm_id, e.order_id),
        client_order_id,
        account_ref: e.account.clone(),
        symbol: pick_local(&e.local_symbol, &e.symbol),
        buy: e.buy,
        qty: e.qty,
        price: e.price,
        fee: None,
        executed_at: Some(e.time),
    })
}

fn venue_status(status: &str) -> VenueOrderStatus {
    match status {
        "Filled" => VenueOrderStatus::Filled,
        "Cancelled" | "ApiCancelled" => VenueOrderStatus::Canceled,
        "Inactive" => VenueOrderStatus::Rejected { reason: "IBKR order inactive".into() },
        _ => VenueOrderStatus::Working,
    }
}

/// One IBKR order state as a venue order update; the caller sets `client_order_id`.
pub(crate) fn order_update(order_id: i32, st: &TwsOrderState) -> VenueOrderUpdate {
    let (order_type, limit_px, stop_px) = match st.order.order_type {
        OrderKind::Mkt => ("market", None, None),
        OrderKind::Lmt(px) => ("limit", Some(px), None),
        OrderKind::Stp(stop) => ("stop", None, Some(stop)),
        OrderKind::StpLmt { stop, limit } => ("stop_limit", Some(limit), Some(stop)),
        OrderKind::Other => ("unsupported", None, None),
    };
    VenueOrderUpdate {
        venue_order_id: venue_order_id(st.perm_id, order_id),
        parent_venue_order_id: None,
        client_order_id: (!st.order.order_ref.is_empty()).then(|| st.order.order_ref.clone()),
        account_ref: st.order.account.clone(),
        symbol: st.symbol.clone(),
        buy: st.order.action == Side::Buy,
        order_type: order_type.into(),
        qty: st.order.qty,
        limit_px,
        stop_px,
        status: venue_status(&st.status),
        cum_qty: st.filled,
        ts: None,
        // TWS order state carries no creation or update time.
        created_at: None,
    }
}

/// `reqExecutions` rows of `account` as fills: one per exec base (its highest
/// revision, so a corrected fill dedupes against the original), each with its
/// commission when IBKR reported one, none executed before `since`.
pub(crate) fn fills_from_executions(
    rows: Vec<TwsEvent>,
    account: &str,
    since: DateTime<Utc>,
    client_ref: impl Fn(i32, &str) -> Option<String>,
    warned: &mut HashSet<String>,
) -> Vec<VenueFill> {
    let mut fees: HashMap<String, (f64, String)> = HashMap::new();
    // (full exec id, fill) per base, in first-seen order.
    let mut kept: Vec<(String, VenueFill)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let e = match row {
            TwsEvent::Commission { exec_id, amount, currency } => {
                if let Some(f) = commission_fee(amount, currency) {
                    fees.insert(exec_id, f);
                }
                continue;
            }
            TwsEvent::Execution(e) if e.account == account => e,
            _ => continue,
        };
        if e.sec_type == SecType::Bag {
            // A combo's own row; its legs arrive as ordinary executions.
            debug!(exec_id = %e.exec_id, "IBKR combo execution is not a fill");
            continue;
        }
        let fill = match fill_from_exec(&e, client_ref(e.order_id, &e.order_ref)) {
            Ok(f) => f,
            Err(missing) => {
                warn!(exec_id = %e.exec_id, missing, "IBKR pulled execution skipped: field missing");
                continue;
            }
        };
        match index.get(&fill.exec_id) {
            None => {
                index.insert(fill.exec_id.clone(), kept.len());
                kept.push((e.exec_id.clone(), fill));
            }
            Some(&i) => {
                let (prev_id, prev) = &kept[i];
                if let Some(w) = correction_warning(&fill.exec_id, (prev.qty, prev.price), (fill.qty, fill.price)) {
                    if warned.insert(fill.exec_id.clone()) {
                        warn!(exec_id = %e.exec_id, "{w}");
                    } else {
                        debug!(exec_id = %e.exec_id, "{w}");
                    }
                }
                if exec_rev(&e.exec_id) > exec_rev(prev_id) {
                    kept[i] = (e.exec_id.clone(), fill);
                }
            }
        }
    }
    kept.into_iter()
        .filter(|(_, f)| f.executed_at.map_or(true, |t| t >= since))
        .map(|(id, mut f)| {
            f.fee = fees.get(&id).cloned().or_else(|| {
                fees.iter().find(|(k, _)| exec_base(k) == f.exec_id).map(|(_, v)| v.clone())
            });
            f
        })
        .collect()
}

#[async_trait::async_trait]
impl ExecutionSource for IbkrTwsAdapter {
    /// `reqExecutions` filtered by account and time: IBKR serves the last ~7
    /// days in one response with no paging, so this is one page and no cursor
    /// (ingest dedupes the overlap on exec id).
    async fn fills_since(&self, account_ref: &str, _scope: &str, _from: Option<&Cursor>, since: DateTime<Utc>) -> Result<PullPage, BrokerError> {
        let client = self.client()?;
        let window = since.max(Utc::now() - chrono::Duration::days(MAX_HISTORY_DAYS));
        let rows = client.executions(account_ref, window).await.map_err(broker_error)?;
        let mut warned = std::mem::take(&mut *self.warned_corrections.lock().unwrap());
        let fills = fills_from_executions(rows, account_ref, since, |id, r| self.client_ref(id, r), &mut warned);
        self.warned_corrections.lock().unwrap().extend(warned);
        Ok(PullPage { fills, next: Cursor(String::new()), more: false })
    }

    async fn open_order_snapshot(&self, account_ref: &str) -> Result<Vec<VenueOrderUpdate>, BrokerError> {
        let client = self.client()?;
        let open = client.open_orders().await.map_err(broker_error)?;
        self.learn(&open);
        Ok(open
            .iter()
            .filter(|(_, _, s)| s.order.account == account_ref)
            .map(|(id, r, s)| {
                let mut u = order_update(*id, s);
                u.client_order_id = self.client_ref(*id, r);
                u
            })
            .collect())
    }

    async fn scopes(&self, _account_ref: &str) -> Result<Vec<String>, BrokerError> {
        Ok(vec![String::new()])
    }

    fn hints(&self) -> PullHints {
        PullHints { intraday_secs: 120, max_history: Some(chrono::Duration::days(MAX_HISTORY_DAYS)), per_symbol: false }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::client::FakeTws;
    use super::*;
    use crate::adapter::BrokerLeg;
    use uuid::Uuid;

    pub(crate) fn aapl() -> TwsContract {
        TwsContract {
            con_id: 265598,
            symbol: "AAPL".into(),
            exchange: "SMART".into(),
            primary_exchange: "NASDAQ".into(),
            currency: "USD".into(),
            min_tick: 0.01,
            lot_size: None,
            name: "APPLE INC".into(),
            isin: None,
            sec_type: SecType::Stk,
            local_symbol: String::new(),
            multiplier: 1.0,
            last_trade: None,
            last_trade_at: None,
            strike: None,
            right: None,
        }
    }

    pub(crate) fn rig() -> (Arc<FakeTws>, Arc<IbkrTwsAdapter>) {
        let fake = Arc::new(FakeTws::new());
        fake.details
            .lock()
            .unwrap()
            .insert(ContractQuery { con_id: Some(265598), ..ContractQuery::default() }, vec![aapl()]);
        let slot: ClientSlot = Arc::new(RwLock::new(Some(fake.clone() as Arc<dyn TwsClient>)));
        (fake, Arc::new(IbkrTwsAdapter::new(slot)))
    }

    fn req(native_id: Option<&str>) -> BrokerOrderRequest {
        BrokerOrderRequest {
            order_id: "7d3c1a52-0000-4000-8000-000000000001".into(),
            symbol: "AAPL".into(),
            native_id: native_id.map(str::to_string),
            quantity: 10.0,
            side: "buy".into(),
            order_type: "limit".into(),
            time_in_force: "day".into(),
            limit_price: Some(190.5),
            stop_price: None,
            external_account_ref: "DU123".into(),
            legs: vec![],
            reduce_only: false,
            post_only: false,
        }
    }

    #[tokio::test]
    async fn an_order_goes_out_by_con_id_with_the_oms_id_as_order_ref() {
        let (fake, adapter) = rig();
        let resp = adapter.submit_order(&req(Some("265598"))).await.unwrap();
        assert_eq!(resp.external_order_id, "100");
        let placed = fake.placed.lock().unwrap().clone();
        assert_eq!(
            placed,
            vec![TwsOrder {
                order_id: 100,
                con_id: 265598,
                symbol: "AAPL".into(),
                exchange: "SMART".into(),
                primary_exchange: "NASDAQ".into(),
                currency: "USD".into(),
                action: Side::Buy,
                qty: 10.0,
                order_type: OrderKind::Lmt(190.5),
                tif: Tif::Day,
                order_ref: "7d3c1a52-0000-4000-8000-000000000001".into(),
                account: "DU123".into(),
                sec_type: SecType::Stk,
                legs: vec![],
                link: Default::default(),
            }]
        );
        // A second order takes a fresh id and reuses the cached contract.
        fake.details.lock().unwrap().clear();
        assert_eq!(adapter.submit_order(&req(Some("265598"))).await.unwrap().external_order_id, "101");
    }

    fn bracket() -> crate::adapter::BrokerGroup {
        let entry = req(Some("265598"));
        let tp = BrokerOrderRequest { order_id: "tp".into(), side: "sell".into(), limit_price: Some(200.0), ..req(Some("265598")) };
        let sl = BrokerOrderRequest {
            order_id: "sl".into(),
            side: "sell".into(),
            order_type: "stop".into(),
            limit_price: None,
            stop_price: Some(180.0),
            ..req(Some("265598"))
        };
        crate::adapter::BrokerGroup { kind: crate::runtime::Contingency::Bracket, orders: vec![entry, tp, sl] }
    }

    #[tokio::test]
    async fn bracket_children_carry_parent_id_and_last_transmits() {
        let (fake, adapter) = rig();
        let ids = adapter.submit_group(&bracket()).await.unwrap();
        assert_eq!(ids.iter().map(|r| r.external_order_id.as_str()).collect::<Vec<_>>(), ["100", "101", "102"]);
        let placed = fake.placed.lock().unwrap().clone();
        let seen: Vec<_> = placed.iter().map(|o| (o.order_id, o.link.parent_id, o.link.hold, o.link.oca_group.clone())).collect();
        // Only the last order transmits, which releases the whole group.
        assert_eq!(seen, vec![(100, 0, true, None), (101, 100, true, None), (102, 100, false, None)]);
        assert_eq!(placed[2].order_type, OrderKind::Stp(180.0));
        assert_eq!(placed[1].action, Side::Sell);
    }

    #[tokio::test]
    async fn an_oco_shares_one_oca_group_and_the_last_transmits() {
        let (fake, adapter) = rig();
        let group = crate::adapter::BrokerGroup { kind: crate::runtime::Contingency::Oco, orders: bracket().orders[1..].to_vec() };
        adapter.submit_group(&group).await.unwrap();
        let placed = fake.placed.lock().unwrap().clone();
        let seen: Vec<_> = placed.iter().map(|o| (o.link.parent_id, o.link.hold, o.link.oca_group.clone())).collect();
        assert_eq!(seen, vec![(0, true, Some("oms-tp".to_string())), (0, false, Some("oms-tp".to_string()))]);
    }

    #[tokio::test]
    async fn a_bad_child_places_nothing() {
        let (fake, adapter) = rig();
        let mut group = bracket();
        group.orders[2].stop_price = None;
        assert!(matches!(adapter.submit_group(&group).await, Err(BrokerError::BrokerRejected(_))));
        assert!(fake.placed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_send_cancels_the_held_orders() {
        let (fake, adapter) = rig();
        // The last child fails. The entry and the first child were sent held and are taken back.
        *fake.fail_place.lock().unwrap() = Some(102);
        assert!(adapter.submit_group(&bracket()).await.is_err());
        assert_eq!(*fake.cancelled.lock().unwrap(), vec![100, 101]);
    }

    #[tokio::test]
    async fn stop_maps_to_stp() {
        let (fake, adapter) = rig();
        let r = BrokerOrderRequest { order_type: "stop".into(), limit_price: None, stop_price: Some(185.0), ..req(Some("265598")) };
        adapter.submit_order(&r).await.unwrap();
        assert_eq!(fake.placed.lock().unwrap()[0].order_type, OrderKind::Stp(185.0));
    }

    #[tokio::test]
    async fn stop_limit_maps_to_stp_lmt() {
        let (fake, adapter) = rig();
        let r = BrokerOrderRequest { order_type: "stop_limit".into(), limit_price: Some(184.5), stop_price: Some(185.0), ..req(Some("265598")) };
        adapter.submit_order(&r).await.unwrap();
        assert_eq!(fake.placed.lock().unwrap()[0].order_type, OrderKind::StpLmt { stop: 185.0, limit: 184.5 });
    }

    #[tokio::test]
    async fn a_stop_without_a_stop_price_is_rejected() {
        let (_, adapter) = rig();
        let r = BrokerOrderRequest { order_type: "stop".into(), limit_price: None, stop_price: None, ..req(Some("265598")) };
        assert!(matches!(adapter.submit_order(&r).await, Err(BrokerError::BrokerRejected(_))));
    }

    #[tokio::test]
    async fn open_stop_order_parses_back_to_stop() {
        let (fake, adapter) = rig();
        let mut stp = sample_state(7, "x");
        stp.order.order_type = OrderKind::Stp(185.0);
        let mut stp_lmt = sample_state(8, "y");
        stp_lmt.perm_id = 4243;
        stp_lmt.order.order_type = OrderKind::StpLmt { stop: 185.0, limit: 184.5 };
        fake.open.lock().unwrap().extend([(7, "x".to_string(), stp), (8, "y".to_string(), stp_lmt)]);
        let snap = adapter.open_order_snapshot("U1").await.unwrap();
        let got: Vec<_> = snap.iter().map(|o| (o.order_type.as_str(), o.limit_px, o.stop_px)).collect();
        assert_eq!(got, vec![("stop", None, Some(185.0)), ("stop_limit", Some(184.5), Some(185.0))]);
    }

    #[tokio::test]
    async fn a_future_order_goes_out_as_fut_on_its_own_exchange() {
        let (fake, adapter) = rig();
        let es = TwsContract {
            con_id: 111,
            symbol: "ES".into(),
            exchange: "CME".into(),
            primary_exchange: String::new(),
            sec_type: SecType::Fut,
            local_symbol: "ESZ6".into(),
            multiplier: 50.0,
            ..aapl()
        };
        fake.details.lock().unwrap().insert(ContractQuery { con_id: Some(111), ..ContractQuery::default() }, vec![es]);
        adapter.submit_order(&req(Some("111"))).await.unwrap();
        let placed = fake.placed.lock().unwrap().clone();
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].sec_type, SecType::Fut);
        assert_eq!(placed[0].exchange, "CME");
        assert!(placed[0].legs.is_empty());
    }

    fn es_leg(con_id: i64, local: &str) -> TwsContract {
        TwsContract {
            con_id,
            symbol: "ES".into(),
            exchange: "CME".into(),
            primary_exchange: String::new(),
            sec_type: SecType::Fut,
            local_symbol: local.into(),
            multiplier: 50.0,
            ..aapl()
        }
    }

    fn roll_req(legs: &[(&str, &str)]) -> BrokerOrderRequest {
        BrokerOrderRequest {
            symbol: "ESZ6-ESH7".into(),
            native_id: None,
            quantity: 4.0,
            limit_price: Some(-1.25),
            legs: legs
                .iter()
                .map(|(id, side)| BrokerLeg { native_id: id.to_string(), side: side.to_string(), ratio: 1 })
                .collect(),
            ..req(None)
        }
    }

    #[tokio::test]
    async fn a_roll_goes_out_as_one_bag_with_two_legs() {
        let (fake, adapter) = rig();
        for (id, local) in [(1, "ESZ6"), (2, "ESH7")] {
            fake.details.lock().unwrap().insert(ContractQuery { con_id: Some(id), ..ContractQuery::default() }, vec![es_leg(id, local)]);
        }
        let resp = adapter.submit_order(&roll_req(&[("1", "sell"), ("2", "buy")])).await.unwrap();
        assert_eq!(resp.external_order_id, "100");
        let placed = fake.placed.lock().unwrap().clone();
        assert_eq!(placed.len(), 1, "one BAG order, not one per leg");
        let bag = &placed[0];
        assert_eq!(bag.sec_type, SecType::Bag);
        assert_eq!(bag.order_ref, "7d3c1a52-0000-4000-8000-000000000001");
        assert_eq!(bag.exchange, "CME");
        assert_eq!((bag.symbol.as_str(), bag.currency.as_str(), bag.con_id), ("ES", "USD", 0));
        assert_eq!(bag.legs, vec![TwsLeg { con_id: 1, ratio: 1, buy: false }, TwsLeg { con_id: 2, ratio: 1, buy: true }]);
        // Always BUY: the legs carry the direction, the limit is the net price as entered.
        assert_eq!(bag.action, Side::Buy);
        assert_eq!((bag.qty, bag.order_type), (4.0, OrderKind::Lmt(-1.25)));
    }

    #[tokio::test]
    async fn a_bag_leg_without_a_con_id_or_a_sell_bag_is_refused() {
        let (fake, adapter) = rig();
        let err = adapter.submit_order(&roll_req(&[("", "sell"), ("2", "buy")])).await.err().unwrap();
        assert!(matches!(err, BrokerError::BrokerRejected(ref m) if m.contains("conId")), "{err}");
        let sell = BrokerOrderRequest { side: "sell".into(), ..roll_req(&[("1", "sell"), ("2", "buy")]) };
        assert!(matches!(adapter.submit_order(&sell).await, Err(BrokerError::BrokerRejected(_))));
        assert!(fake.placed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_order_without_a_con_id_is_rejected_before_sending() {
        let (fake, adapter) = rig();
        let err = adapter.submit_order(&req(None)).await.err().unwrap();
        assert!(matches!(err, BrokerError::BrokerRejected(ref m) if m == "instrument has no IBKR conId; import it first"));
        assert!(fake.placed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_cancel_while_disconnected_is_transient() {
        let (fake, adapter) = rig();
        fake.set_connected(false);
        let err = adapter.cancel_order("100", "AAPL").await.err().unwrap();
        assert!(matches!(err, BrokerError::Network(ref m) if m == "IBKR gateway reconnecting; retry"));
        assert!(fake.cancelled.lock().unwrap().is_empty());
        // No client yet at all: the same.
        let empty = IbkrTwsAdapter::new(Arc::new(RwLock::new(None)));
        assert!(matches!(empty.cancel_order("100", "AAPL").await, Err(BrokerError::Network(_))));
    }

    #[test]
    fn a_notice_on_place_is_an_unknown_outcome_not_a_reject() {
        let api = |code| broker_error(TwsError::Api { code, message: "x".into() });
        assert!(matches!(api(2109), BrokerError::Network(_)));
        assert!(matches!(api(202), BrokerError::Network(_)));
        assert!(matches!(api(201), BrokerError::BrokerRejected(_)));
        assert!(matches!(api(135), BrokerError::NoSuchOrder(_)));
    }

    #[tokio::test]
    async fn order_status_finds_by_order_ref_then_by_id() {
        let (fake, adapter) = rig();
        let state = |status: &str, ref_: &str| TwsOrderState {
            status: status.into(),
            filled: 10.0,
            remaining: 0.0,
            avg_fill_price: 190.0,
            symbol: "AAPL".into(),
            perm_id: 0,
            order: TwsOrder {
                order_id: 5,
                con_id: 265598,
                symbol: "AAPL".into(),
                exchange: "SMART".into(),
                primary_exchange: "NASDAQ".into(),
                currency: "USD".into(),
                action: Side::Buy,
                qty: 10.0,
                order_type: OrderKind::Mkt,
                tif: Tif::Day,
                order_ref: ref_.into(),
                account: "DU123".into(),
                sec_type: SecType::Stk,
                legs: vec![],
                link: Default::default(),
            },
        };
        fake.completed.lock().unwrap().push((5, "oms-a".into(), state("Filled", "oms-a")));
        fake.completed.lock().unwrap().push((6, "".into(), state("Cancelled", "")));
        let s = adapter.order_status("oms-a", "999", "AAPL").await.unwrap();
        assert_eq!(s.outcome, BrokerOrderOutcome::Filled);
        let s = adapter.order_status("oms-b", "6", "AAPL").await.unwrap();
        assert_eq!(s.outcome, BrokerOrderOutcome::Canceled);
        assert!(matches!(adapter.order_status("oms-c", "7", "AAPL").await, Err(BrokerError::NoSuchOrder(_))));
    }

    #[test]
    fn error_codes_map() {
        use ErrorClass::*;
        for (code, class) in [
            (201, Reject),
            (202, Info),
            (135, NoSuchOrder),
            (10147, NoSuchOrder),
            (10148, NoSuchOrder),
            (1100, Transient),
            (1101, Transient),
            (1102, Transient),
            (2110, Transient),
            (504, Transient),
            (2104, Info),
            (2106, Info),
            (2158, Info),
            (399, Reject),
            (1999, Reject),
            (2000, Info),
            (2999, Info),
        ] {
            assert_eq!(map_error(code, ""), class, "code {code}");
        }
    }

    fn ex(exec_id: &str, account: &str, qty: f64, price: f64, mins_ago: i64) -> TwsEvent {
        TwsEvent::Execution(TwsExecution {
            exec_id: exec_id.into(),
            order_id: 42,
            perm_id: 555,
            order_ref: "".into(),
            account: account.into(),
            symbol: "AAPL".into(),
            local_symbol: "AAPL".into(),
            con_id: 265598,
            sec_type: SecType::Stk,
            buy: false,
            qty,
            price,
            time: Utc::now() - chrono::Duration::minutes(mins_ago),
        })
    }

    fn fut_ex(exec_id: &str, local: &str, sec_type: SecType) -> TwsEvent {
        let TwsEvent::Execution(mut e) = ex(exec_id, "U1", 1.0, 5000.0, 1) else { unreachable!() };
        e.symbol = "ES".into();
        e.local_symbol = local.into();
        e.sec_type = sec_type;
        TwsEvent::Execution(e)
    }

    fn pulled(rows: Vec<TwsEvent>) -> Vec<VenueFill> {
        fills_from_executions(rows, "U1", DateTime::<Utc>::MIN_UTC, |_, _| None, &mut HashSet::new())
    }

    #[test]
    fn two_expiries_of_one_root_map_to_two_symbols() {
        let fills = pulled(vec![fut_ex("e1.01", "ESZ6", SecType::Fut), fut_ex("e2.01", "ESH7", SecType::Fut)]);
        assert_eq!(fills.iter().map(|f| f.symbol.as_str()).collect::<Vec<_>>(), ["ESZ6", "ESH7"]);
    }

    #[test]
    fn stock_fill_symbol_is_unchanged() {
        let fills = pulled(vec![ex("e1.01", "U1", 3.0, 190.0, 1)]);
        assert_eq!(fills[0].symbol, "AAPL");
    }

    #[test]
    fn bag_execution_is_not_a_fill() {
        assert!(pulled(vec![fut_ex("e1.01", "ES-ZN", SecType::Bag)]).is_empty());
    }

    #[tokio::test]
    async fn con_id_lookup_of_a_future_sends_no_security_type() {
        let fake = Arc::new(FakeTws::new());
        let es = TwsContract { con_id: 111, symbol: "ES".into(), exchange: "CME".into(), primary_exchange: String::new(), sec_type: SecType::Fut, local_symbol: "ESZ6".into(), multiplier: 50.0, ..aapl() };
        fake.add_contract(es);
        let slot: ClientSlot = Arc::new(RwLock::new(Some(fake.clone() as Arc<dyn TwsClient>)));
        let adapter = IbkrTwsAdapter::new(slot);
        let client = adapter.client().unwrap();
        let c = adapter.contract(client.as_ref(), 111).await.unwrap();
        assert_eq!(c.local_symbol, "ESZ6");
    }

    #[test]
    fn corrected_execution_dedupes_to_one_fill_by_base_id() {
        let rows = vec![
            ex("0000e0d5.6551a1b2.01.01", "U1", 3.0, 190.0, 5),
            ex("0000e0d5.6551a1b2.01.02", "U1", 3.0, 190.0, 5),
            TwsEvent::Commission { exec_id: "0000e0d5.6551a1b2.01.02".into(), amount: 1.5, currency: "USD".into() },
        ];
        let fills = fills_from_executions(rows, "U1", DateTime::<Utc>::MIN_UTC, |_, _| None, &mut HashSet::new());
        assert_eq!(fills.len(), 1);
        // The base id: the same id the stream sent the original under.
        assert_eq!(fills[0].exec_id, "0000e0d5.6551a1b2.01");
        assert_eq!((fills[0].venue_order_id.as_str(), fills[0].account_ref.as_str()), ("555", "U1"));
        assert_eq!(fills[0].fee, Some((1.5, "USD".to_string())));
    }

    #[test]
    fn correction_with_changed_qty_warns() {
        let w = correction_warning("b", (3.0, 190.0), (2.0, 190.0)).expect("a changed qty warns");
        assert!(w.contains("qty 3 -> 2") && w.contains("NOT amended"), "{w}");
        assert!(correction_warning("b", (3.0, 190.0), (3.0, 191.0)).is_some());
        assert_eq!(correction_warning("b", (3.0, 190.0), (3.0, 190.0)), None);
        // The pull keeps the highest revision's figures.
        let rows = || vec![ex("b.02", "U1", 2.0, 190.0, 1), ex("b.01", "U1", 3.0, 190.0, 1)];
        let mut warned = HashSet::new();
        let fills = fills_from_executions(rows(), "U1", DateTime::<Utc>::MIN_UTC, |_, _| None, &mut warned);
        assert_eq!((fills.len(), fills[0].qty), (1, 2.0));
        // Warned once per base: a repeat pull only debug-logs it.
        assert!(warned.contains("b"));
        fills_from_executions(rows(), "U1", DateTime::<Utc>::MIN_UTC, |_, _| None, &mut warned);
        assert_eq!(warned.len(), 1);
    }

    #[tokio::test]
    async fn fills_since_pulls_one_account_and_drops_older_fills() {
        let (fake, adapter) = rig();
        let id = Uuid::new_v4();
        adapter.learn(&[(42, id.to_string(), sample_state(42, &id.to_string()))]);
        fake.executions.lock().unwrap().extend([
            ex("new.01", "U1", 1.0, 10.0, 1),
            ex("old.01", "U1", 1.0, 10.0, 60),
            ex("other.01", "U2", 1.0, 10.0, 1),
            ex("", "U1", 1.0, 10.0, 1),
        ]);
        let page = adapter.fills_since("U1", "", None, Utc::now() - chrono::Duration::minutes(30)).await.unwrap();
        assert_eq!(page.fills.iter().map(|f| f.exec_id.as_str()).collect::<Vec<_>>(), ["new"]);
        assert_eq!(page.fills[0].client_order_id.as_deref(), Some(id.to_string().as_str()));
        assert_eq!((page.more, page.next.clone()), (false, Cursor(String::new())));
        let h = adapter.hints();
        assert_eq!((h.intraday_secs, h.max_history, h.per_symbol), (120, Some(chrono::Duration::days(7)), false));
        assert_eq!(adapter.scopes("U1").await.unwrap(), vec![String::new()]);
    }

    fn sample_state(id: i32, order_ref: &str) -> TwsOrderState {
        TwsOrderState {
            status: "Submitted".into(),
            filled: 1.0,
            remaining: 9.0,
            avg_fill_price: 10.0,
            symbol: "AAPL".into(),
            perm_id: 4242,
            order: TwsOrder {
                order_id: id,
                con_id: 265598,
                symbol: "AAPL".into(),
                exchange: "SMART".into(),
                primary_exchange: "NASDAQ".into(),
                currency: "USD".into(),
                action: Side::Sell,
                qty: 10.0,
                order_type: OrderKind::Mkt,
                tif: Tif::Day,
                order_ref: order_ref.into(),
                account: "U1".into(),
                sec_type: SecType::Stk,
                legs: vec![],
                link: Default::default(),
            },
        }
    }

    #[tokio::test]
    async fn open_order_snapshot_is_per_account() {
        let (fake, adapter) = rig();
        let mut other = sample_state(8, "");
        other.order.account = "U2".into();
        fake.open.lock().unwrap().extend([(7, "x".to_string(), sample_state(7, "x")), (8, String::new(), other)]);
        let snap = adapter.open_order_snapshot("U1").await.unwrap();
        assert_eq!(snap.len(), 1);
        assert_eq!((snap[0].venue_order_id.as_str(), snap[0].client_order_id.as_deref(), snap[0].cum_qty), ("4242", Some("x"), 1.0));
        assert_eq!((snap[0].buy, snap[0].order_type.as_str(), snap[0].status.clone()), (false, "market", VenueOrderStatus::Working));
    }

    #[tokio::test]
    async fn cancel_by_perm_id_resolves_to_order_id() {
        let (fake, adapter) = rig();
        fake.open.lock().unwrap().push((-3, String::new(), sample_state(-3, "")));
        adapter.cancel_order("4242", "AAPL").await.unwrap();
        assert_eq!(*fake.cancelled.lock().unwrap(), vec![-3]);
        // An OMS order's own API order id still cancels directly.
        let id = adapter.submit_order(&req(Some("265598"))).await.unwrap().external_order_id;
        adapter.cancel_order(&id, "AAPL").await.unwrap();
        assert_eq!(*fake.cancelled.lock().unwrap(), vec![-3, id.parse::<i32>().unwrap()]);
    }

    #[tokio::test]
    async fn cancel_unknown_perm_id_is_no_such_order_not_a_blind_cancel() {
        let (fake, adapter) = rig();
        // 77 could be an unrelated orderId at IBKR: it must not be sent.
        for id in ["987654321", "77"] {
            assert!(matches!(adapter.cancel_order(id, "AAPL").await, Err(BrokerError::NoSuchOrder(_))), "{id}");
        }
        assert!(fake.cancelled.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn order_status_finds_an_adopted_order_by_perm_id() {
        let (fake, adapter) = rig();
        fake.completed.lock().unwrap().push((-3, String::new(), sample_state(-3, "")));
        let s = adapter.order_status("4242", "4242", "AAPL").await.unwrap();
        assert_eq!(s.executed_qty, 1.0);
    }

    #[test]
    fn ibkr_order_update_has_no_created_time() {
        let u = order_update(7, &sample_state(7, "ref"));
        assert_eq!((u.created_at, u.ts), (None, None));
    }
}
