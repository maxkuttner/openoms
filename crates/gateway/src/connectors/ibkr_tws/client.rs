//! The seam between the IBKR_TWS connector and the TWS API.
//!
//! [`TwsClient`] is everything the adapter, the instrument resolver and the
//! daily-stats refresh need from IB Gateway. [`IbapiClient`] implements it over
//! the `ibapi` crate's async client; tests use the scripted [`FakeTws`].

use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use futures_util::StreamExt;
use ibapi::contracts::{ComboLeg, Contract, Currency, Exchange, LegAction, OptionRight, SecurityType, Symbol};
use ibapi::market_data::historical::{BarSize, BarTimestamp, WhatToShow};
use ibapi::market_data::realtime::TickTypes;
use ibapi::market_data::MarketDataType;
use ibapi::orders::{order_builder, Action, ExecutionFilter, Executions, Order, OrderData, OrderUpdate, Orders, TimeInForce};
use ibapi::subscriptions::SubscriptionItem;
use ibapi::Client;
use tokio::sync::broadcast;

use crate::md::bars::BarTier;
use crate::md::closes::CloseKind;

/// How long a one-shot snapshot or list request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const EVENT_CAPACITY: usize = 1024;

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum TwsError {
    #[error("not connected to IB Gateway")]
    NotConnected,
    #[error("IB error {code}: {message}")]
    Api { code: i32, message: String },
    /// TWS error 326: another API client holds this client id.
    #[error("client id {0} is already in use by another API client")]
    ClientIdInUse(i32),
    #[error("{0}")]
    Other(String),
}

impl From<ibapi::Error> for TwsError {
    fn from(e: ibapi::Error) -> Self {
        match e {
            ibapi::Error::Notice(n) => TwsError::Api { code: n.code, message: n.message },
            ibapi::Error::ClientIdInUse { client_id } => TwsError::ClientIdInUse(client_id),
            e if e.is_connection_lost() => TwsError::NotConnected,
            e => TwsError::Other(e.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrderKind {
    Mkt,
    Lmt(f64),
    Stp(f64),
    StpLmt { stop: f64, limit: f64 },
    /// An order type the OMS does not model; seen on venue orders only.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tif {
    Day,
    Gtc,
}

/// The IBKR security types the OMS trades. `Bag` is a multi-leg combo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SecType {
    #[default]
    Stk,
    Fut,
    Opt,
    Bag,
}

impl SecType {
    pub fn as_ibkr(self) -> &'static str {
        match self {
            SecType::Stk => "STK",
            SecType::Fut => "FUT",
            SecType::Opt => "OPT",
            SecType::Bag => "BAG",
        }
    }

    pub fn parse(s: &str) -> Option<SecType> {
        match s {
            "STK" => Some(SecType::Stk),
            "FUT" => Some(SecType::Fut),
            "OPT" => Some(SecType::Opt),
            "BAG" => Some(SecType::Bag),
            _ => None,
        }
    }

    fn to_ibapi(self) -> SecurityType {
        match self {
            SecType::Stk => SecurityType::Stock,
            SecType::Fut => SecurityType::Future,
            SecType::Opt => SecurityType::Option,
            SecType::Bag => SecurityType::Spread,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TwsContract {
    pub con_id: i64,
    pub symbol: String,
    pub exchange: String,
    pub primary_exchange: String,
    pub currency: String,
    pub min_tick: f64,
    pub lot_size: Option<f64>,
    pub name: String,
    pub isin: Option<String>,
    pub sec_type: SecType,
    /// IBKR `localSymbol` (`ESZ6`): the OMS symbol of a derivative. `symbol` is the root (`ES`).
    pub local_symbol: String,
    /// Contract multiplier; 1.0 for stocks.
    pub multiplier: f64,
    /// Last trading day, when the contract has one.
    pub last_trade: Option<NaiveDate>,
    /// Last trading instant (day + time in the contract's zone), when known.
    pub last_trade_at: Option<DateTime<Utc>>,
    pub strike: Option<f64>,
    /// `"C"` or `"P"` for options.
    pub right: Option<String>,
}

/// One leg of a combo order.
#[derive(Debug, Clone, PartialEq)]
pub struct TwsLeg {
    pub con_id: i64,
    pub ratio: i32,
    pub buy: bool,
}

/// How an order links to others in a bracket or OCA group.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TwsLink {
    /// The parent order id of a bracket child. 0: none.
    pub parent_id: i32,
    /// The OCA group of an OCO pair. Its orders cancel each other, with block.
    pub oca_group: Option<String>,
    /// Do not transmit yet. Only the last order of a group transmits, and that sends them all.
    pub hold: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TwsOrder {
    pub order_id: i32,
    /// 0 for a BAG: its legs name the contracts.
    pub con_id: i64,
    /// IBKR `symbol` (the root, `ES`). Sent only for a BAG, which IBKR names by
    /// its underlying; a single contract goes by its conId.
    pub symbol: String,
    pub exchange: String,
    pub primary_exchange: String,
    pub currency: String,
    pub action: Side,
    pub qty: f64,
    pub order_type: OrderKind,
    pub tif: Tif,
    pub order_ref: String,
    pub account: String,
    pub sec_type: SecType,
    /// Empty for single-instrument orders.
    pub legs: Vec<TwsLeg>,
    pub link: TwsLink,
}

/// One order as the broker reports it: status, fills, and the order echoed back
/// (enough for a `BrokerOpenOrder`: order ref, order id, symbol, filled qty).
#[derive(Debug, Clone, PartialEq)]
pub struct TwsOrderState {
    /// IB's status string (`Submitted`, `Filled`, `Cancelled`, ...).
    pub status: String,
    pub filled: f64,
    pub remaining: f64,
    pub avg_fill_price: f64,
    pub symbol: String,
    /// IBKR's permanent order id: stable across API client ids and sessions; 0 when unknown.
    pub perm_id: i64,
    pub order: TwsOrder,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TwsEvent {
    /// An order's current state: from `openOrder`, or an `orderStatus` merged
    /// into the last `openOrder` seen for the id.
    Order { order_id: i32, order_ref: String, state: TwsOrderState },
    Execution(TwsExecution),
    Commission { exec_id: String, amount: f64, currency: String },
    Error { order_id: Option<i32>, code: i32, message: String },
    Disconnected,
}

/// What a market-data tick moves on a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickField {
    Bid,
    Ask,
    Last,
    BidSize,
    AskSize,
}

/// One market-data tick of a line (`reqMktData`), reduced to what a quote needs.
#[derive(Debug, Clone, PartialEq)]
pub enum TwsTick {
    /// A price or size. `delayed`: IBKR sent it as a delayed tick type (66-71).
    Value { field: TickField, value: f64, delayed: bool },
    /// The market data type IBKR reports for the line (`marketDataType`):
    /// delayed (3, delayed-frozen 4) or not (1 real-time, 2 frozen).
    DataType { delayed: bool },
    /// IBKR has no bid (or ask) now (it sends -1): that side is gone.
    Cleared { field: TickField },
    /// IBKR ended the line: `code` is the notice that refused or ended it
    /// (354 no market-data subscription, 10197 competing session, …), `None`
    /// when the subscription failed otherwise (a reconnect resets every line).
    /// Nothing follows it.
    Ended { code: Option<i32>, message: String },
}

/// Notices that refuse or end one market-data line (the connection is fine):
/// no security definition, no market-data subscription, delayed data not
/// enabled, a competing live session.
pub const LINE_REFUSALS: &[i32] = &[200, 354, 10168, 10197];

/// One line's ticks. Ends when IBKR ends the line or the socket drops.
pub type TickStream = futures_util::stream::BoxStream<'static, TwsTick>;

/// Cancels one line at IBKR (`cancelMktData`). Awaited: once it returns the
/// cancel is written, so a request sent after it reaches IBKR after it
/// (dropping an ibapi subscription also cancels, but from a spawned task, in
/// no set order with what follows).
pub type LineCancel = Box<dyn FnOnce() -> futures_util::future::BoxFuture<'static, ()> + Send>;

/// One open market-data line.
pub struct QuoteLine {
    pub ticks: TickStream,
    pub cancel: LineCancel,
}

/// One print of a tick-by-tick trade stream (`reqTickByTickData` AllLast),
/// or its end.
#[derive(Debug, Clone, PartialEq)]
pub enum TwsTrade {
    /// IBKR does not say which side aggressed.
    Print { price: f64, size: f64, time: DateTime<Utc> },
    /// IBKR ended the stream: `code` is the notice that refused or ended it
    /// (10189 no tick-by-tick subscription, 10190 too many tick-by-tick
    /// requests, …), `None` when the subscription failed otherwise. Nothing
    /// follows it.
    Ended { code: Option<i32>, message: String },
}

/// Notices that refuse or end one tick-by-tick stream: those of a quote line,
/// plus no tick-by-tick data for the contract or its subscription (10189) and
/// IBKR's own cap on tick-by-tick requests (10190).
pub const TRADE_REFUSALS: &[i32] = &[200, 354, 10168, 10197, 10189, 10190];

/// One open tick-by-tick trade stream.
pub struct TradeLine {
    pub trades: futures_util::stream::BoxStream<'static, TwsTrade>,
    /// `cancelTickByTickData`, awaited like a [`LineCancel`].
    pub cancel: LineCancel,
}

/// What a session close is for this security type. A future's daily TRADES bar
/// at IBKR closes at the exchange settlement price (CME daily bars settle), so
/// its close is a settlement: an assumption on IBKR's bar construction, not a
/// separate settlement request. Stocks and options close officially.
pub fn close_kind(sec_type: SecType) -> CloseKind {
    match sec_type {
        SecType::Fut => CloseKind::Settlement,
        _ => CloseKind::OfficialClose,
    }
}

/// The close of the daily bar dated exactly `session`, or `None`: another
/// day's bar is never passed off as this session's.
pub(crate) fn session_bar(bars: &[(NaiveDate, f64)], session: NaiveDate) -> Option<f64> {
    bars.iter().find(|(d, c)| *d == session && c.is_finite() && *c > 0.0).map(|(_, c)| *c)
}

/// An `ibapi` market-data tick as [`TwsTick`]s: bid/ask/last and their sizes,
/// live or delayed, and the line's market data type. IBKR's "no price" (-1 or
/// 0) and every other tick type are dropped.
pub(crate) fn to_tws_ticks(t: &TickTypes) -> Vec<TwsTick> {
    use ibapi::contracts::tick_types::TickType as T;
    let field = |tt: &T| -> Option<(TickField, bool)> {
        Some(match tt {
            T::Bid => (TickField::Bid, false),
            T::Ask => (TickField::Ask, false),
            T::Last => (TickField::Last, false),
            T::BidSize => (TickField::BidSize, false),
            T::AskSize => (TickField::AskSize, false),
            T::DelayedBid => (TickField::Bid, true),
            T::DelayedAsk => (TickField::Ask, true),
            T::DelayedLast => (TickField::Last, true),
            T::DelayedBidSize => (TickField::BidSize, true),
            T::DelayedAskSize => (TickField::AskSize, true),
            _ => return None,
        })
    };
    let price = |tt: &T, value: f64| match field(tt) {
        Some((f @ (TickField::Bid | TickField::Ask | TickField::Last), delayed)) if value.is_finite() && value > 0.0 => {
            Some(TwsTick::Value { field: f, value, delayed })
        }
        // -1 (or 0): no bid/ask now. A last trade cannot be undone, so its "none" is dropped.
        Some((f @ (TickField::Bid | TickField::Ask), _)) => Some(TwsTick::Cleared { field: f }),
        _ => None,
    };
    let size = |tt: &T, value: f64| {
        field(tt)
            .filter(|(f, _)| matches!(f, TickField::BidSize | TickField::AskSize))
            .filter(|_| value.is_finite() && value >= 0.0)
            .map(|(field, delayed)| TwsTick::Value { field, value, delayed })
    };
    match t {
        TickTypes::Price(p) => price(&p.tick_type, p.price).into_iter().collect(),
        TickTypes::Size(s) => size(&s.tick_type, s.size).into_iter().collect(),
        TickTypes::PriceSize(ps) => price(&ps.price_tick_type, ps.price).into_iter().chain(size(&ps.size_tick_type, ps.size)).collect(),
        TickTypes::MarketDataType(m) => match m {
            MarketDataType::Delayed | MarketDataType::DelayedFrozen => vec![TwsTick::DataType { delayed: true }],
            MarketDataType::Realtime | MarketDataType::Frozen => vec![TwsTick::DataType { delayed: false }],
            _ => vec![],
        },
        _ => vec![],
    }
}

/// One execution as IBKR reports it (`execDetails` / `reqExecutions`).
/// `account` is the IBKR account number it booked to.
#[derive(Debug, Clone, PartialEq)]
pub struct TwsExecution {
    pub exec_id: String,
    pub order_id: i32,
    pub perm_id: i64,
    pub order_ref: String,
    pub account: String,
    /// IBKR `symbol`: the root for a future (`ES`).
    pub symbol: String,
    /// IBKR `localSymbol` (`ESZ6`): what the OMS keys the fill by.
    pub local_symbol: String,
    pub con_id: i64,
    pub sec_type: SecType,
    pub buy: bool,
    pub qty: f64,
    pub price: f64,
    pub time: DateTime<Utc>,
}

/// A contract lookup; exchange defaults to SMART. `sec_type: None` leaves the
/// security type unset: a conId lookup matches any type, a symbol search is STK.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ContractQuery {
    pub symbol: Option<String>,
    pub exchange: Option<String>,
    pub currency: Option<String>,
    pub con_id: Option<i64>,
    /// IBKR `localSymbol` (`ESZ6`); like a conId it names one contract, so no type or exchange is implied.
    pub local_symbol: Option<String>,
    pub sec_type: Option<SecType>,
    pub include_expired: bool,
    /// One option's terms, to find that contract (with `symbol` and `sec_type: Opt`).
    pub option: Option<OptionTerms>,
}

/// An option contract's terms as IBKR matches them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OptionTerms {
    pub expiry: NaiveDate,
    /// `"C"` or `"P"`.
    pub right: &'static str,
    /// The strike in thousandths, as OCC writes it (kept whole so a query can be a map key).
    pub strike_thousandths: u64,
    /// IBKR's trading class: the OCC root (`SPXW` for SPX weeklies).
    pub trading_class: String,
}

impl ContractQuery {
    /// The security type sent to IBKR, `None` for none. IBKR matches every field
    /// set, so a conId lookup must not name a type (it may be a future); a
    /// symbol search without one is a stock search.
    fn wire_sec_type(&self) -> Option<SecType> {
        self.sec_type.or(if self.con_id.is_none() && self.local_symbol.is_none() { Some(SecType::Stk) } else { None })
    }
}

/// One IB Gateway API session. Connected as the master client id 0, the
/// order-update stream and `open_orders` also carry orders entered by hand in
/// TWS or the IBKR apps (`reqAutoOpenOrders(true)`); under any other client id
/// they cover only that client's orders.
#[async_trait]
pub trait TwsClient: Send + Sync {
    async fn next_order_id(&self) -> Result<i32, TwsError>;
    async fn place(&self, o: &TwsOrder) -> Result<(), TwsError>;
    async fn cancel(&self, order_id: i32) -> Result<(), TwsError>;
    /// Orders working at the broker: `(order_id, order_ref, state)`.
    ///
    /// Also teaches the client each order's ref: `Status` events carry the
    /// `order_ref` only for ids it has seen, so callers run this on every
    /// (re)connect before relying on `Status.order_ref`.
    async fn open_orders(&self) -> Result<Vec<(i32, String, TwsOrderState)>, TwsError>;
    /// Orders that finished (API orders only); also records their refs, like `open_orders`.
    async fn completed_orders(&self) -> Result<Vec<(i32, String, TwsOrderState)>, TwsError>;
    /// `Execution` and `Commission` events of `account` since `since` (IBKR
    /// serves about the last 7 days, in one response, no paging). TWS also
    /// replays these onto [`TwsClient::events`], so consumers dedupe by `exec_id`.
    async fn executions(&self, account: &str, since: DateTime<Utc>) -> Result<Vec<TwsEvent>, TwsError>;
    async fn contract_details(&self, q: &ContractQuery) -> Result<Vec<TwsContract>, TwsError>;
    /// Symbol search. Results carry `min_tick: 0.0`, no lot size and no ISIN:
    /// follow up with `contract_details` for the tradable facts.
    async fn matching_symbols(&self, pattern: &str) -> Result<Vec<TwsContract>, TwsError>;
    async fn managed_accounts(&self) -> Result<Vec<String>, TwsError>;
    /// The close of the daily bar dated `session` (exchange date) from IBKR's
    /// history, with its kind ([`close_kind`]); `None` when IBKR has no bar
    /// for that date (no session, or no trade). One historical request.
    async fn daily_close(&self, _con_id: i64, _sec_type: SecType, _exchange: &str, _session: NaiveDate) -> Result<Option<(f64, CloseKind)>, TwsError> {
        Err(TwsError::Other("daily closes are not supported by this client".into()))
    }
    /// The bars of `tier` with open time in `[start, end)` from IBKR's history,
    /// oldest first: one historical request, so `end - start` must not exceed
    /// [`crate::md::bars::max_request_span`]. For `H1` IBKR is asked for 30-minute
    /// bars (its hourly bars open at session offsets such as 09:30, not on the
    /// UTC hour) and those come back as they are: the caller aggregates them.
    /// Only regular trading hours are asked for (the venue calendar's session
    /// hours drive gap detection). Intraday bars carry their UTC start; daily bars their
    /// exchange date at 00:00 UTC. Volume is `None` where IBKR sends none.
    async fn historical_bars(&self, _con_id: i64, _sec_type: SecType, _exchange: &str, _tier: BarTier, _start: DateTime<Utc>, _end: DateTime<Utc>) -> Result<Vec<TwsBar>, TwsError> {
        Err(TwsError::Other("bar history is not supported by this client".into()))
    }
    /// Stream one contract's bid, ask, last and sizes (`reqMktData`), live
    /// where the account is subscribed and delayed otherwise (the client asks
    /// for market data type 3 at connect). Takes one IBKR market-data line.
    async fn quote_stream(&self, _con_id: i64, _sec_type: SecType, _exchange: &str) -> Result<QuoteLine, TwsError> {
        Err(TwsError::Other("quote streams are not supported by this client".into()))
    }
    /// Stream one contract's trades as they print (`reqTickByTickData`
    /// AllLast). IBKR allows few of these at once (see
    /// `feed::IBKR_MAX_TICK_BY_TICK`).
    async fn trade_stream(&self, _con_id: i64, _sec_type: SecType, _exchange: &str) -> Result<TradeLine, TwsError> {
        Err(TwsError::Other("trade streams are not supported by this client".into()))
    }
    /// A round trip to IB Gateway (the server-time request): the session's
    /// heartbeat. The default only checks the socket.
    async fn ping(&self) -> Result<(), TwsError> {
        self.connected().then_some(()).ok_or(TwsError::NotConnected)
    }
    fn events(&self) -> broadcast::Receiver<TwsEvent>;
    fn connected(&self) -> bool;
    /// Closes the API socket so the client id is free for the next session.
    /// Synchronous so a drop guard can call it.
    fn shutdown(&self);
}

/// One historical bar as IBKR reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct TwsBar {
    pub time: DateTime<Utc>,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// `None` where IBKR sends none (midpoint history has no volume).
    pub volume: Option<f64>,
}

/// What history to ask for: trades, except for a class with none (FX: midpoint).
/// Every class the connector lists today trades.
/// Trading hours of a history request. Stocks and options: regular hours only,
/// explicitly, since the venue calendar's session hours drive gap detection and
/// extended-hours bars would read as unexpected. Futures: all hours, because a
/// CME session spans the night and its calendar says so.
fn history_hours(sec_type: SecType) -> ibapi::market_data::TradingHours {
    match sec_type {
        SecType::Fut => ibapi::market_data::TradingHours::Extended,
        SecType::Stk | SecType::Opt | SecType::Bag => ibapi::market_data::TradingHours::Regular,
    }
}

fn what_to_show(sec_type: SecType) -> WhatToShow {
    match sec_type {
        SecType::Stk | SecType::Fut | SecType::Opt | SecType::Bag => WhatToShow::Trades,
    }
}

// ---------------------------------------------------------------------------
// ibapi implementation
// ---------------------------------------------------------------------------

type OrderRefs = Arc<Mutex<HashMap<i32, String>>>;
/// Last `openOrder` per IBKR order id, so an `orderStatus` (which names only
/// the id) becomes a whole order state.
type OrderCache = Arc<Mutex<HashMap<i32, TwsOrderState>>>;

/// [`TwsClient`] over `ibapi`'s async client. One order-update subscription,
/// owned by a background task, feeds [`TwsClient::events`].
pub struct IbapiClient {
    client: Arc<Client>,
    events: broadcast::Sender<TwsEvent>,
    order_refs: OrderRefs,
    pump: tokio::task::JoinHandle<()>,
}

/// Messages per second the OMS sends to IB Gateway, across all its clients.
/// IBKR allows 50 per gateway (shared with TWS and other API clients) and
/// rejects the excess with error 100; a line rebuild alone is up to 90
/// `reqMktData` plus their cancels, on the session that carries orders.
pub const MESSAGES_PER_SECOND: u32 = 40;

/// The one budget every connection shares (clones share it): a request over
/// it waits, never fails.
fn rate_limiter() -> ibapi::RateLimiter {
    static LIMITER: std::sync::OnceLock<ibapi::RateLimiter> = std::sync::OnceLock::new();
    LIMITER.get_or_init(|| ibapi::RateLimiter::per_second(MESSAGES_PER_SECOND)).clone()
}

impl IbapiClient {
    /// Connects to IB Gateway at `addr` (`host:port`) as `client_id`, paced
    /// by the shared [`MESSAGES_PER_SECOND`] budget, and asks for delayed
    /// (type 3) market data. As the master client id 0 it also binds
    /// orders entered in TWS (`reqAutoOpenOrders(true)`), so they stream too.
    pub async fn connect(addr: &str, client_id: i32) -> Result<Self, TwsError> {
        let client = Client::builder().address(addr).client_id(client_id).rate_limiter(rate_limiter()).connect().await?;
        client.switch_market_data_type(MarketDataType::Delayed).await?;
        let client = Arc::new(client);
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let order_refs: OrderRefs = Arc::default();
        let pump = tokio::spawn(pump_order_updates(client.clone(), events.clone(), order_refs.clone(), OrderCache::default()));
        if client_id == 0 {
            // Its updates fan out to the order-update stream the pump reads.
            drop(client.auto_open_orders(true).await?);
        }
        Ok(Self { client, events, order_refs, pump })
    }

    fn ensure_connected(&self) -> Result<(), TwsError> {
        self.connected().then_some(()).ok_or(TwsError::NotConnected)
    }
}

impl Drop for IbapiClient {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

/// Reads the single order-update subscription for the client's life,
/// resubscribing after a connection loss and announcing it with `Disconnected`.
async fn pump_order_updates(client: Arc<Client>, tx: broadcast::Sender<TwsEvent>, refs: OrderRefs, orders: OrderCache) {
    loop {
        match client.order_update_stream().await {
            Ok(mut stream) => {
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(SubscriptionItem::Data(update)) => {
                            for ev in update_events(update, &refs, &orders) {
                                let _ = tx.send(ev);
                            }
                        }
                        Ok(SubscriptionItem::Notice(n)) => {
                            let _ = tx.send(TwsEvent::Error { order_id: n.request_id, code: n.code, message: n.message });
                        }
                        Err(ibapi::Error::Notice(n)) => {
                            let _ = tx.send(TwsEvent::Error { order_id: n.request_id, code: n.code, message: n.message });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "TWS order-update stream error");
                            break;
                        }
                    }
                }
            }
            // Still connected but the subscription is taken: back off, don't announce a disconnect.
            Err(ibapi::Error::AlreadySubscribed) if client.is_connected() => {
                tracing::warn!("TWS order-update stream is already subscribed; retrying");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => tracing::warn!(error = %e, "TWS order-update subscribe failed"),
        }
        let _ = tx.send(TwsEvent::Disconnected);
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Terminal (reconnect gave up / shut down): stop. A timeout just retries.
        if let Ok(Err(e)) = tokio::time::timeout(Duration::from_secs(60), client.wait_connected()).await {
            tracing::warn!(error = %e, "TWS client is gone; order-update pump stops");
            return;
        }
    }
}

fn update_events(update: OrderUpdate, refs: &OrderRefs, orders: &OrderCache) -> Vec<TwsEvent> {
    let lookup = |id: i32| refs.lock().unwrap().get(&id).cloned().unwrap_or_default();
    match update {
        OrderUpdate::OrderStatus(s) => {
            let mut cache = orders.lock().unwrap();
            let Some(state) = cache.get_mut(&s.order_id) else {
                tracing::warn!(order_id = s.order_id, perm_id = s.perm_id, status = s.status.as_str(), "IBKR orderStatus before its openOrder; skipped");
                return vec![];
            };
            state.status = s.status.as_str().to_string();
            state.filled = s.filled;
            state.remaining = s.remaining;
            state.avg_fill_price = s.average_fill_price.unwrap_or(state.avg_fill_price);
            if s.perm_id != 0 {
                state.perm_id = s.perm_id;
            }
            vec![TwsEvent::Order { order_id: s.order_id, order_ref: lookup(s.order_id), state: state.clone() }]
        }
        OrderUpdate::OpenOrder(d) => {
            if !d.order.order_ref.is_empty() {
                refs.lock().unwrap().insert(d.order_id, d.order.order_ref.clone());
            }
            let (id, order_ref, state) = to_tws_order_state(&d, false, None);
            orders.lock().unwrap().insert(id, state.clone());
            vec![TwsEvent::Order { order_id: id, order_ref, state }]
        }
        OrderUpdate::ExecutionData(d) => {
            let mut e = to_tws_execution(d);
            if e.order_ref.is_empty() {
                e.order_ref = lookup(e.order_id);
            }
            vec![TwsEvent::Execution(e)]
        }
        OrderUpdate::CommissionReport(c) => {
            vec![TwsEvent::Commission { exec_id: c.execution_id, amount: c.commission, currency: c.currency }]
        }
        _ => vec![],
    }
}

/// The contract's `localSymbol`, or its `symbol` when IBKR sent none.
fn local_or_symbol(c: &Contract) -> String {
    pick_local(&c.local_symbol, c.symbol.as_str())
}

/// `local` unless empty, else `symbol`: the OMS symbol of an IBKR contract.
pub(crate) fn pick_local(local: &str, symbol: &str) -> String {
    if local.is_empty() { symbol } else { local }.to_string()
}

fn to_tws_execution(d: ibapi::orders::ExecutionData) -> TwsExecution {
    let e = d.execution;
    TwsExecution {
        time: exec_time_or_now(&e.time),
        exec_id: e.execution_id,
        order_id: e.order_id,
        perm_id: e.perm_id,
        order_ref: e.order_reference,
        account: e.account_number,
        symbol: d.contract.symbol.to_string(),
        local_symbol: local_or_symbol(&d.contract),
        con_id: i64::from(d.contract.contract_id),
        sec_type: SecType::parse(d.contract.security_type.as_str()).unwrap_or_default(),
        buy: matches!(e.side, ibapi::orders::ExecutionSide::Bought),
        qty: e.shares,
        price: e.price,
    }
}

/// `reqExecutions`' time filter: `yyyymmdd-hh:mm:ss`, which TWS reads as UTC.
pub(crate) fn exec_filter_time(t: DateTime<Utc>) -> String {
    t.format("%Y%m%d-%H:%M:%S").to_string()
}

/// TWS sends execution times as `yyyymmdd  hh:mm:ss <IANA zone>` in the login
/// timezone (`ibapi` passes the string through raw); a zone-less `yyyymmdd hh:mm:ss`
/// or `yyyymmdd-hh:mm:ss` is taken as UTC. `None` when unparseable or the zone is unknown.
fn parse_exec_time(s: &str) -> Option<DateTime<Utc>> {
    let mut parts = s.split([' ', '-']).filter(|p| !p.is_empty());
    let (d, t) = (parts.next()?, parts.next()?);
    let naive = NaiveDateTime::parse_from_str(&format!("{d} {t}"), "%Y%m%d %H:%M:%S").ok()?;
    match parts.next() {
        None => Some(naive.and_utc()),
        Some(zone) => {
            let tz: chrono_tz::Tz = zone.parse().ok()?;
            Some(tz.from_local_datetime(&naive).earliest()?.with_timezone(&Utc))
        }
    }
}

/// [`parse_exec_time`], falling back to now (with a warning) so a bad timestamp
/// never drops a fill. The fill's identity is its exec id, not its time.
fn exec_time_or_now(s: &str) -> DateTime<Utc> {
    parse_exec_time(s).unwrap_or_else(|| {
        tracing::warn!(time = s, "unparseable TWS execution time; using receive time");
        Utc::now()
    })
}

fn bar_date(ts: &BarTimestamp) -> NaiveDate {
    let d = match ts {
        BarTimestamp::Date(d) => *d,
        BarTimestamp::DateTime(t) => t.date(),
    };
    NaiveDate::from_ymd_opt(d.year(), d.month() as u32, d.day() as u32).unwrap_or_default()
}

fn con_id_i32(con_id: i64) -> Result<i32, TwsError> {
    i32::try_from(con_id).map_err(|_| TwsError::Other(format!("conId {con_id} does not fit the TWS API's 32-bit contract id")))
}

/// A contract by conId. STK routes via the given exchange (SMART) with a
/// primary; FUT/OPT carry the exchange itself (CME), never SMART.
fn ib_contract(con_id: i64, sec_type: SecType, exchange: &str, primary: &str, currency: &str) -> Result<Contract, TwsError> {
    Ok(Contract {
        contract_id: con_id_i32(con_id)?,
        security_type: sec_type.to_ibapi(),
        exchange: Exchange::new(exchange),
        primary_exchange: Exchange::new(primary),
        currency: Currency::new(currency),
        ..Contract::default()
    })
}

/// A combo (BAG) contract: the root symbol, currency and exchange, and one
/// combo leg per conId with its own action. IBKR's order action applies on top
/// (always BUY from the adapter; see `IbkrTwsAdapter::submit_bag`).
fn bag_contract(o: &TwsOrder) -> Result<Contract, TwsError> {
    let combo_legs = o
        .legs
        .iter()
        .map(|l| {
            Ok(ComboLeg {
                contract_id: con_id_i32(l.con_id)?,
                ratio: l.ratio,
                action: if l.buy { LegAction::Buy } else { LegAction::Sell },
                exchange: o.exchange.clone(),
                ..ComboLeg::default()
            })
        })
        .collect::<Result<Vec<_>, TwsError>>()?;
    Ok(Contract {
        symbol: Symbol::new(o.symbol.clone()),
        security_type: SecurityType::Spread,
        exchange: Exchange::new(&o.exchange),
        currency: Currency::new(&o.currency),
        combo_legs,
        ..Contract::default()
    })
}

/// A contract's last trade day + time in its own zone as a UTC instant.
/// `date` is `YYYYMMDD` (a bare `YYYYMM` month is `None`); `time` is `HH:MM`
/// or `HH:MM:SS`. No time -> `None`.
pub(crate) fn last_trade_instant(date: &str, time: Option<&str>, tz: &str) -> Option<DateTime<Utc>> {
    let time = time.map(str::trim).filter(|t| !t.is_empty())?;
    let d = NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    let t = chrono::NaiveTime::parse_from_str(time, "%H:%M:%S").or_else(|_| chrono::NaiveTime::parse_from_str(time, "%H:%M")).ok()?;
    let zone: chrono_tz::Tz = tz.parse().ok()?;
    Some(zone.from_local_datetime(&d.and_time(t)).earliest()?.with_timezone(&Utc))
}

/// `(last trade day, last trade instant)` of a contract. `raw` is
/// `last_trade_date_or_contract_month`, which TWS may send as `YYYYMMDD [HH:MM[:SS] [zone]]`;
/// `last_trade_time` (only filled for some feeds) wins for the time, `tz_id` is the
/// contract's zone when `raw` names none. A bare `YYYYMM` month has no day; no time gives no instant.
pub(crate) fn last_trade_from(raw: &str, last_trade_time: &str, tz_id: &str) -> (Option<NaiveDate>, Option<DateTime<Utc>>) {
    let mut parts = raw.split_whitespace();
    let date_s = parts.next().unwrap_or("");
    let Ok(date) = NaiveDate::parse_from_str(date_s, "%Y%m%d") else { return (None, None) };
    let raw_time = parts.next();
    let raw_zone = parts.next();
    let time = last_trade_time.split_whitespace().next().or(raw_time);
    let zone = raw_zone.unwrap_or(tz_id);
    (Some(date), last_trade_instant(date_s, time, zone))
}

/// `None` (with a warning) for a derivative whose multiplier is missing or malformed:
/// guessing 1.0 would misprice every notional. Stocks default to 1.0.
fn to_tws_contract(
    c: &Contract,
    min_tick: f64,
    lot_size: Option<f64>,
    name: String,
    isin: Option<String>,
    last_trade_time: &str,
    tz_id: &str,
) -> Option<TwsContract> {
    let sec_type = SecType::parse(c.security_type.as_str()).unwrap_or_default();
    let multiplier = match (c.multiplier.trim().parse::<f64>(), sec_type) {
        (Ok(m), _) if m > 0.0 => m,
        (_, SecType::Stk) => 1.0,
        _ => {
            tracing::warn!(con_id = c.contract_id, symbol = %c.symbol, multiplier = %c.multiplier, "derivative contract without a usable multiplier; skipped");
            return None;
        }
    };
    let (last_trade, last_trade_at) = last_trade_from(&c.last_trade_date_or_contract_month, last_trade_time, tz_id);
    Some(TwsContract {
        con_id: c.contract_id as i64,
        symbol: c.symbol.to_string(),
        exchange: c.exchange.to_string(),
        primary_exchange: c.primary_exchange.to_string(),
        currency: c.currency.to_string(),
        min_tick,
        lot_size,
        name,
        isin,
        sec_type,
        local_symbol: c.local_symbol.clone(),
        multiplier,
        last_trade,
        last_trade_at,
        strike: (c.strike != 0.0).then_some(c.strike),
        right: c.right.as_ref().map(|r| r.as_str().to_string()),
    })
}

/// `(ordered qty, filled, remaining, avg fill price)` of one order report.
/// Open-order reports carry the full size in `total_quantity`; completed-order
/// reports carry the unfilled remainder there (ordered = total + filled).
/// An `OrderStatus` row, when present, is authoritative for fills.
fn order_quantities(completed: bool, total: f64, filled_qty: f64, status: Option<(f64, f64, Option<f64>)>) -> (f64, f64, f64, f64) {
    let (qty, filled, remaining) = if completed {
        (total + filled_qty, filled_qty, total)
    } else {
        (total, filled_qty, (total - filled_qty).max(0.0))
    };
    match status {
        Some((f, r, avg)) => (qty, f, r, avg.unwrap_or(0.0)),
        None => (qty, filled, remaining, 0.0),
    }
}

/// The order kind of a TWS order: `auxPrice` is the stop price.
fn order_kind(o: &Order) -> OrderKind {
    match (o.order_type.as_str(), o.limit_price, o.aux_price) {
        ("MKT", _, _) => OrderKind::Mkt,
        ("LMT", Some(limit), _) => OrderKind::Lmt(limit),
        ("STP", _, Some(stop)) => OrderKind::Stp(stop),
        ("STP LMT", Some(limit), Some(stop)) => OrderKind::StpLmt { stop, limit },
        _ => OrderKind::Other,
    }
}

/// The TWS order for a kind.
fn tws_order(action: Action, qty: f64, kind: OrderKind) -> Result<Order, TwsError> {
    Ok(match kind {
        OrderKind::Mkt => order_builder::market_order(action, qty),
        OrderKind::Lmt(px) => order_builder::limit_order(action, qty, px),
        OrderKind::Stp(stop) => order_builder::stop(action, qty, stop),
        OrderKind::StpLmt { stop, limit } => Order {
            order_type: "STP LMT".into(),
            limit_price: Some(limit),
            aux_price: Some(stop),
            ..order_builder::market_order(action, qty)
        },
        OrderKind::Other => return Err(TwsError::Other("cannot place an order of an unmodelled type".into())),
    })
}

fn to_tws_order_state(d: &OrderData, completed: bool, status: Option<(f64, f64, Option<f64>)>) -> (i32, String, TwsOrderState) {
    let o = &d.order;
    let (qty, filled, remaining, avg_fill_price) = order_quantities(completed, o.total_quantity, o.filled_quantity, status);
    let order = TwsOrder {
        order_id: d.order_id,
        con_id: d.contract.contract_id as i64,
        symbol: d.contract.symbol.to_string(),
        exchange: d.contract.exchange.to_string(),
        primary_exchange: d.contract.primary_exchange.to_string(),
        currency: d.contract.currency.to_string(),
        action: if matches!(o.action, Action::Buy) { Side::Buy } else { Side::Sell },
        qty,
        order_type: order_kind(o),
        tif: if matches!(o.tif, TimeInForce::GoodTillCanceled) { Tif::Gtc } else { Tif::Day },
        order_ref: o.order_ref.clone(),
        account: o.account.clone(),
        sec_type: SecType::parse(d.contract.security_type.as_str()).unwrap_or_default(),
        legs: d
            .contract
            .combo_legs
            .iter()
            .map(|l| TwsLeg { con_id: l.contract_id as i64, ratio: l.ratio, buy: l.action == LegAction::Buy })
            .collect(),
        link: TwsLink {
            parent_id: o.parent_id,
            oca_group: (!o.oca_group.is_empty()).then(|| o.oca_group.clone()),
            hold: !o.transmit,
        },
    };
    let state = TwsOrderState {
        status: d.order_state.status.as_str().to_string(),
        filled,
        remaining,
        avg_fill_price,
        symbol: local_or_symbol(&d.contract),
        perm_id: o.perm_id,
        order,
    };
    (d.order_id, o.order_ref.clone(), state)
}

/// Joins an orders stream's `OrderData` rows with their `OrderStatus` rows.
fn join_orders(rows: Vec<Orders>, completed: bool, refs: &OrderRefs) -> Vec<(i32, String, TwsOrderState)> {
    let mut statuses = HashMap::new();
    for r in &rows {
        if let Orders::OrderStatus(s) = r {
            statuses.insert(s.order_id, (s.filled, s.remaining, s.average_fill_price));
        }
    }
    rows.iter()
        .filter_map(|r| match r {
            Orders::OrderData(d) => Some(to_tws_order_state(d, completed, statuses.get(&d.order_id).copied())),
            _ => None,
        })
        .inspect(|(id, order_ref, _)| {
            if !order_ref.is_empty() {
                refs.lock().unwrap().insert(*id, order_ref.clone());
            }
        })
        .collect()
}

#[async_trait]
impl TwsClient for IbapiClient {
    async fn next_order_id(&self) -> Result<i32, TwsError> {
        self.ensure_connected()?;
        Ok(self.client.next_order_id())
    }

    async fn place(&self, o: &TwsOrder) -> Result<(), TwsError> {
        self.ensure_connected()?;
        let action = match o.action {
            Side::Buy => Action::Buy,
            Side::Sell => Action::Sell,
        };
        let mut order = tws_order(action, o.qty, o.order_type)?;
        order.tif = match o.tif {
            Tif::Day => TimeInForce::Day,
            Tif::Gtc => TimeInForce::GoodTillCanceled,
        };
        order.order_ref = o.order_ref.clone();
        order.account = o.account.clone();
        order.parent_id = o.link.parent_id;
        order.transmit = !o.link.hold;
        if let Some(group) = &o.link.oca_group {
            order.oca_group = group.clone();
            order.oca_type = ibapi::orders::OcaType::CancelWithBlock;
        }
        let contract = if o.legs.is_empty() {
            ib_contract(o.con_id, o.sec_type, &o.exchange, &o.primary_exchange, &o.currency)?
        } else {
            bag_contract(o)?
        };
        self.order_refs.lock().unwrap().insert(o.order_id, o.order_ref.clone());
        self.client.submit_order(o.order_id, &contract, &order).await?;
        Ok(())
    }

    async fn cancel(&self, order_id: i32) -> Result<(), TwsError> {
        self.ensure_connected()?;
        // The confirmation arrives on the order-update stream; drop this subscription.
        drop(self.client.cancel_order(order_id, "").await?);
        Ok(())
    }

    async fn open_orders(&self) -> Result<Vec<(i32, String, TwsOrderState)>, TwsError> {
        self.ensure_connected()?;
        let mut sub = self.client.open_orders().await?;
        Ok(join_orders(sub.collect_to_end_within(REQUEST_TIMEOUT).await?, false, &self.order_refs))
    }

    async fn completed_orders(&self) -> Result<Vec<(i32, String, TwsOrderState)>, TwsError> {
        self.ensure_connected()?;
        let mut sub = self.client.completed_orders(true).await?;
        Ok(join_orders(sub.collect_to_end_within(REQUEST_TIMEOUT).await?, true, &self.order_refs))
    }

    async fn executions(&self, account: &str, since: DateTime<Utc>) -> Result<Vec<TwsEvent>, TwsError> {
        self.ensure_connected()?;
        // Days back to reach `since` (today counts as one), at most IBKR's 7.
        let days = (Utc::now().date_naive() - since.date_naive()).num_days().clamp(0, 6) as i32 + 1;
        let filter = ExecutionFilter {
            account_code: account.to_string(),
            time: exec_filter_time(since),
            last_n_days: days,
            ..ExecutionFilter::default()
        };
        let mut sub = self.client.executions(filter).await?;
        let rows = sub.collect_to_end_within(REQUEST_TIMEOUT).await?;
        Ok(rows
            .into_iter()
            .map(|r| match r {
                Executions::ExecutionData(d) => TwsEvent::Execution(to_tws_execution(d)),
                Executions::CommissionReport(c) => {
                    TwsEvent::Commission { exec_id: c.execution_id, amount: c.commission, currency: c.currency }
                }
            })
            .collect())
    }

    async fn contract_details(&self, q: &ContractQuery) -> Result<Vec<TwsContract>, TwsError> {
        self.ensure_connected()?;
        let contract = Contract {
            contract_id: con_id_i32(q.con_id.unwrap_or(0))?,
            symbol: Symbol::new(q.symbol.clone().unwrap_or_default()),
            local_symbol: q.local_symbol.clone().unwrap_or_default(),
            exchange: Exchange::new(q.exchange.as_deref().unwrap_or(if q.local_symbol.is_some() { "" } else { "SMART" })),
            currency: Currency::new(q.currency.clone().unwrap_or_default()),
            primary_exchange: Exchange::new(""),
            security_type: q.wire_sec_type().map_or_else(|| SecurityType::Other(String::new()), SecType::to_ibapi),
            include_expired: q.include_expired,
            ..Contract::default()
        };
        let contract = match &q.option {
            None => contract,
            Some(o) => Contract {
                last_trade_date_or_contract_month: o.expiry.format("%Y%m%d").to_string(),
                right: Some(if o.right == "C" { OptionRight::Call } else { OptionRight::Put }),
                strike: o.strike_thousandths as f64 / 1000.0,
                trading_class: o.trading_class.clone(),
                ..contract
            },
        };
        let details = self.client.contract_details(&contract).await?;
        Ok(details
            .into_iter()
            .filter_map(|d| {
                let isin = d.sec_id_list.iter().find(|t| t.tag == "ISIN").map(|t| t.value.clone());
                to_tws_contract(&d.contract, d.min_tick, d.size_increment, d.long_name.clone(), isin, &d.last_trade_time, &d.time_zone_id)
            })
            .collect())
    }

    async fn matching_symbols(&self, pattern: &str) -> Result<Vec<TwsContract>, TwsError> {
        self.ensure_connected()?;
        let found = self.client.matching_symbols(pattern).await?;
        Ok(found
            .into_iter()
            .filter_map(|d| to_tws_contract(&d.contract, 0.0, None, d.contract.description.clone(), None, "", ""))
            .collect())
    }

    async fn managed_accounts(&self) -> Result<Vec<String>, TwsError> {
        self.ensure_connected()?;
        Ok(self.client.managed_accounts().await?)
    }

    async fn daily_close(&self, con_id: i64, sec_type: SecType, exchange: &str, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, TwsError> {
        self.ensure_connected()?;
        let contract = ib_contract(con_id, sec_type, exchange, "", "")?;
        // Back from now to a little before `session` (IBKR counts trading days;
        // a few extra cover weekends). At most 365 D, IBKR's longest day
        // duration: older is not asked for.
        // Assumption to verify live: the RTH daily TRADES bar of a future
        // closes at the exchange settlement (see `close_kind`).
        let back = (Utc::now().date_naive() - session).num_days().clamp(0, 362) as i32 + 3;
        let data = self
            .client
            .historical_data(&contract, BarSize::Day)
            .duration(ibapi::market_data::historical::Duration::days(back))
            .what_to_show(WhatToShow::Trades)
            .fetch()
            .await?;
        let bars: Vec<(NaiveDate, f64)> = data.bars.iter().map(|b| (bar_date(&b.date), b.close)).collect();
        Ok(session_bar(&bars, session).map(|c| (c, close_kind(sec_type))))
    }

    async fn historical_bars(&self, con_id: i64, sec_type: SecType, exchange: &str, tier: BarTier, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<TwsBar>, TwsError> {
        self.ensure_connected()?;
        let contract = ib_contract(con_id, sec_type, exchange, "", "")?;
        let secs = (end - start).num_seconds().max(1);
        let (size, duration) = match tier {
            BarTier::M1 => (BarSize::Min, ibapi::market_data::historical::Duration::seconds(secs as i32)),
            BarTier::H1 => (BarSize::Min30, ibapi::market_data::historical::Duration::days(((secs + 86_399) / 86_400) as i32)),
            // One request for any span: IBKR takes at most 365 D, so longer is
            // asked in years (rounded up; the extra is filtered out below).
            BarTier::D1 => {
                let days = (secs + 86_399) / 86_400;
                let duration = if days <= 365 {
                    ibapi::market_data::historical::Duration::days(days as i32)
                } else {
                    ibapi::market_data::historical::Duration::years(((days + 364) / 365) as i32)
                };
                (BarSize::Day, duration)
            }
        };
        let ending = time::OffsetDateTime::from_unix_timestamp(end.timestamp()).map_err(|e| TwsError::Other(e.to_string()))?;
        let data = self
            .client
            .historical_data(&contract, size)
            .duration(duration)
            .ending(ending)
            .trading_hours(history_hours(sec_type))
            .what_to_show(what_to_show(sec_type))
            .fetch()
            .await?;
        let has_volume = matches!(what_to_show(sec_type), WhatToShow::Trades);
        Ok(data
            .bars
            .iter()
            .filter_map(|b| {
                let time = match &b.date {
                    BarTimestamp::DateTime(t) => DateTime::from_timestamp(t.unix_timestamp(), 0)?,
                    BarTimestamp::Date(_) => bar_date(&b.date).and_hms_opt(0, 0, 0)?.and_utc(),
                };
                Some(TwsBar { time, open: b.open, high: b.high, low: b.low, close: b.close, volume: (has_volume && b.volume >= 0.0).then_some(b.volume) })
            })
            .filter(|b| b.time >= start && b.time < end)
            .collect())
    }

    async fn quote_stream(&self, con_id: i64, sec_type: SecType, exchange: &str) -> Result<QuoteLine, TwsError> {
        self.ensure_connected()?;
        let contract = ib_contract(con_id, sec_type, exchange, "", "")?;
        let sub = self.client.market_data(&contract).subscribe().await?;
        // A clone shares the request: cancelling it cancels the line, and the
        // drop of the last clone then sends nothing more.
        let handle = sub.clone();
        let cancel: LineCancel = Box::new(move || Box::pin(async move { handle.cancel().await }));
        // Notices (e.g. 10167 "displaying delayed data") are not ticks, except
        // those refusing the line; any error ends the line with `Ended`, and
        // nothing is read after it.
        let ticks = sub
            .scan(false, |ended, item| {
                if *ended {
                    return std::future::ready(None);
                }
                let out = match item {
                    Ok(SubscriptionItem::Data(t)) => to_tws_ticks(&t),
                    Ok(SubscriptionItem::Notice(n)) if LINE_REFUSALS.contains(&n.code) => {
                        *ended = true;
                        vec![TwsTick::Ended { code: Some(n.code), message: n.message }]
                    }
                    Ok(SubscriptionItem::Notice(_)) => vec![],
                    Err(ibapi::Error::Notice(n)) => {
                        *ended = true;
                        vec![TwsTick::Ended { code: Some(n.code), message: n.message }]
                    }
                    Err(e) => {
                        *ended = true;
                        vec![TwsTick::Ended { code: None, message: e.to_string() }]
                    }
                };
                std::future::ready(Some(futures_util::stream::iter(out)))
            })
            .flatten();
        Ok(QuoteLine { ticks: Box::pin(ticks), cancel })
    }

    async fn trade_stream(&self, con_id: i64, sec_type: SecType, exchange: &str) -> Result<TradeLine, TwsError> {
        self.ensure_connected()?;
        let contract = ib_contract(con_id, sec_type, exchange, "", "")?;
        // 0 ticks: no history, the stream from now on.
        let sub = self.client.tick_by_tick(&contract, 0).all_last().await?;
        let handle = sub.clone();
        let cancel: LineCancel = Box::new(move || Box::pin(async move { handle.cancel().await }));
        let trades = sub
            .scan(false, |ended, item| {
                if *ended {
                    return std::future::ready(None);
                }
                let out = match item {
                    Ok(SubscriptionItem::Data(t)) => DateTime::from_timestamp(t.time.unix_timestamp(), t.time.nanosecond())
                        .map(|time| TwsTrade::Print { price: t.price, size: t.size, time }),
                    Ok(SubscriptionItem::Notice(n)) if TRADE_REFUSALS.contains(&n.code) => {
                        *ended = true;
                        Some(TwsTrade::Ended { code: Some(n.code), message: n.message })
                    }
                    Ok(SubscriptionItem::Notice(_)) => None,
                    Err(ibapi::Error::Notice(n)) => {
                        *ended = true;
                        Some(TwsTrade::Ended { code: Some(n.code), message: n.message })
                    }
                    Err(e) => {
                        *ended = true;
                        Some(TwsTrade::Ended { code: None, message: e.to_string() })
                    }
                };
                std::future::ready(Some(futures_util::stream::iter(out)))
            })
            .flatten();
        Ok(TradeLine { trades: Box::pin(trades), cancel })
    }

    async fn ping(&self) -> Result<(), TwsError> {
        self.ensure_connected()?;
        self.client.server_time().await?;
        Ok(())
    }

    fn events(&self) -> broadcast::Receiver<TwsEvent> {
        self.events.subscribe()
    }

    fn connected(&self) -> bool {
        self.client.is_connected()
    }

    fn shutdown(&self) {
        self.pump.abort();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            rt.spawn(async move { client.disconnect().await });
        }
    }
}

// ---------------------------------------------------------------------------
// Scripted fake for tests
// ---------------------------------------------------------------------------

/// A scripted [`TwsClient`]: contract lookups answer from `details`, orders are
/// recorded, ids count up from 100, events are injected through `events_tx`.
#[cfg(test)]
pub(crate) struct FakeTws {
    pub connected: AtomicBool,
    next_id: AtomicI32,
    pub details: Mutex<HashMap<ContractQuery, Vec<TwsContract>>>,
    /// Contracts registered with `add_contract`; answer any query they match.
    pub contracts: Mutex<Vec<TwsContract>>,
    pub symbols: Mutex<HashMap<String, Vec<TwsContract>>>,
    pub accounts: Mutex<Vec<String>>,
    pub open: Mutex<Vec<(i32, String, TwsOrderState)>>,
    pub completed: Mutex<Vec<(i32, String, TwsOrderState)>>,
    pub executions: Mutex<Vec<TwsEvent>>,
    pub placed: Mutex<Vec<TwsOrder>>,
    pub cancelled: Mutex<Vec<i32>>,
    /// Set: placing this order id fails.
    pub fail_place: Mutex<Option<i32>>,
    pub events_tx: broadcast::Sender<TwsEvent>,
    /// Heartbeats answered.
    pub pings: std::sync::atomic::AtomicUsize,
    /// Set: every heartbeat fails with this.
    pub ping_error: Mutex<Option<String>>,
    /// Set: every heartbeat hangs.
    pub ping_hangs: AtomicBool,
    /// Daily bars by conId, for `daily_close`.
    pub daily_bars: Mutex<HashMap<i64, Vec<(NaiveDate, f64)>>>,
    /// Scripted bars by conId, for `historical_bars`.
    pub bars: Mutex<HashMap<i64, Vec<TwsBar>>>,
    /// Bar requests answered: (conId, tier, start, end).
    pub bar_requests: Mutex<Vec<(i64, BarTier, DateTime<Utc>, DateTime<Utc>)>>,
    /// Scripted IBKR errors for bar requests, by (conId, request end).
    pub bar_errors: Mutex<HashMap<(i64, DateTime<Utc>), (i32, String)>>,
    /// Historical requests answered (`daily_close` and `historical_bars` calls).
    pub history_requests: std::sync::atomic::AtomicUsize,
    /// Open market-data lines by conId: send ticks into a line with [`FakeTws::tick`].
    pub lines: Mutex<HashMap<i64, tokio::sync::mpsc::UnboundedSender<TwsTick>>>,
    /// conIds asked for a line, in order.
    pub subscribed: Mutex<Vec<i64>>,
    /// Line requests and cancels, in order: `("open" | "cancel", conId)`;
    /// trade streams as `("trades" | "cancel trades", conId)`.
    pub line_calls: Arc<Mutex<Vec<(&'static str, i64)>>>,
    /// Open tick-by-tick trade streams by conId: send into one with [`FakeTws::trade`].
    pub trade_lines: Mutex<HashMap<i64, tokio::sync::mpsc::UnboundedSender<TwsTrade>>>,
}

#[cfg(test)]
impl FakeTws {
    pub fn new() -> Self {
        Self {
            connected: AtomicBool::new(true),
            next_id: AtomicI32::new(100),
            details: Mutex::default(),
            contracts: Mutex::default(),
            symbols: Mutex::default(),
            accounts: Mutex::default(),
            open: Mutex::default(),
            completed: Mutex::default(),
            executions: Mutex::default(),
            placed: Mutex::default(),
            cancelled: Mutex::default(),
            fail_place: Mutex::default(),
            events_tx: broadcast::channel(EVENT_CAPACITY).0,
            pings: Default::default(),
            ping_error: Mutex::default(),
            ping_hangs: AtomicBool::new(false),
            daily_bars: Mutex::default(),
            bars: Mutex::default(),
            bar_requests: Mutex::default(),
            bar_errors: Mutex::default(),
            history_requests: Default::default(),
            lines: Mutex::default(),
            subscribed: Mutex::default(),
            line_calls: Arc::default(),
            trade_lines: Mutex::default(),
        }
    }

    /// Send `tick` on `con_id`'s open line; false when no line is open.
    pub fn tick(&self, con_id: i64, tick: TwsTick) -> bool {
        self.lines.lock().unwrap().get(&con_id).is_some_and(|tx| tx.send(tick).is_ok())
    }

    /// Send `trade` on `con_id`'s open trade stream; false when none is open.
    pub fn trade(&self, con_id: i64, trade: TwsTrade) -> bool {
        self.trade_lines.lock().unwrap().get(&con_id).is_some_and(|tx| tx.send(trade).is_ok())
    }

    /// conIds with a trade stream open now (opened and not cancelled).
    pub fn trading(&self) -> std::collections::BTreeSet<i64> {
        let mut open = std::collections::BTreeSet::new();
        for (call, con_id) in self.line_calls.lock().unwrap().iter() {
            match *call {
                "trades" => open.insert(*con_id),
                "cancel trades" => open.remove(con_id),
                _ => continue,
            };
        }
        open
    }

    pub fn add_contract(&self, c: TwsContract) {
        self.contracts.lock().unwrap().push(c);
    }

    pub fn set_connected(&self, up: bool) {
        self.connected.store(up, Ordering::SeqCst);
    }

    fn up(&self) -> Result<(), TwsError> {
        self.connected().then_some(()).ok_or(TwsError::NotConnected)
    }
}

#[cfg(test)]
#[async_trait]
impl TwsClient for FakeTws {
    async fn next_order_id(&self) -> Result<i32, TwsError> {
        self.up()?;
        Ok(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    async fn place(&self, o: &TwsOrder) -> Result<(), TwsError> {
        self.up()?;
        if *self.fail_place.lock().unwrap() == Some(o.order_id) {
            return Err(TwsError::Api { code: 201, message: "order rejected".into() });
        }
        self.placed.lock().unwrap().push(o.clone());
        Ok(())
    }

    async fn cancel(&self, order_id: i32) -> Result<(), TwsError> {
        self.up()?;
        self.cancelled.lock().unwrap().push(order_id);
        Ok(())
    }

    async fn open_orders(&self) -> Result<Vec<(i32, String, TwsOrderState)>, TwsError> {
        self.up()?;
        Ok(self.open.lock().unwrap().clone())
    }

    async fn completed_orders(&self) -> Result<Vec<(i32, String, TwsOrderState)>, TwsError> {
        self.up()?;
        Ok(self.completed.lock().unwrap().clone())
    }

    /// Every scripted event, the executions narrowed to `account` (dropping
    /// those before `since` is the source's job, so it is left to it).
    async fn executions(&self, account: &str, _since: DateTime<Utc>) -> Result<Vec<TwsEvent>, TwsError> {
        self.up()?;
        let all = self.executions.lock().unwrap().clone();
        Ok(all.into_iter().filter(|e| !matches!(e, TwsEvent::Execution(x) if x.account != account)).collect())
    }

    async fn contract_details(&self, q: &ContractQuery) -> Result<Vec<TwsContract>, TwsError> {
        self.up()?;
        if let Some(found) = self.details.lock().unwrap().get(q) {
            return Ok(found.clone());
        }
        Ok(self
            .contracts
            .lock()
            .unwrap()
            .iter()
            .filter(|c| {
                q.wire_sec_type().is_none_or(|t| t == c.sec_type)
                    && q.symbol.as_ref().is_none_or(|s| *s == c.symbol)
                    && q.exchange.as_ref().is_none_or(|e| *e == c.exchange)
                    && q.currency.as_ref().is_none_or(|u| *u == c.currency)
                    && q.con_id.is_none_or(|i| i == c.con_id)
                    && q.local_symbol.as_ref().is_none_or(|l| *l == c.local_symbol)
                    && q.option.as_ref().is_none_or(|o| {
                        c.last_trade == Some(o.expiry)
                            && c.right.as_deref() == Some(o.right)
                            && c.strike.is_some_and(|k| (k * 1000.0).round() as u64 == o.strike_thousandths)
                            && c.local_symbol.split(' ').next() == Some(o.trading_class.as_str())
                    })
            })
            .cloned()
            .collect())
    }

    async fn matching_symbols(&self, pattern: &str) -> Result<Vec<TwsContract>, TwsError> {
        self.up()?;
        Ok(self.symbols.lock().unwrap().get(pattern).cloned().unwrap_or_default())
    }

    async fn managed_accounts(&self) -> Result<Vec<String>, TwsError> {
        self.up()?;
        Ok(self.accounts.lock().unwrap().clone())
    }

    async fn daily_close(&self, con_id: i64, sec_type: SecType, _exchange: &str, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, TwsError> {
        self.up()?;
        self.history_requests.fetch_add(1, Ordering::SeqCst);
        let bars = self.daily_bars.lock().unwrap().get(&con_id).cloned().unwrap_or_default();
        Ok(session_bar(&bars, session).map(|c| (c, close_kind(sec_type))))
    }

    async fn historical_bars(&self, con_id: i64, _sec_type: SecType, _exchange: &str, tier: BarTier, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<TwsBar>, TwsError> {
        self.up()?;
        self.history_requests.fetch_add(1, Ordering::SeqCst);
        self.bar_requests.lock().unwrap().push((con_id, tier, start, end));
        if let Some((code, message)) = self.bar_errors.lock().unwrap().get(&(con_id, end)).cloned() {
            return Err(TwsError::Api { code, message });
        }
        let all = self.bars.lock().unwrap().get(&con_id).cloned().unwrap_or_default();
        Ok(all.into_iter().filter(|b| b.time >= start && b.time < end).collect())
    }

    async fn quote_stream(&self, con_id: i64, _sec_type: SecType, _exchange: &str) -> Result<QuoteLine, TwsError> {
        self.up()?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.lines.lock().unwrap().insert(con_id, tx);
        self.subscribed.lock().unwrap().push(con_id);
        self.line_calls.lock().unwrap().push(("open", con_id));
        let calls = self.line_calls.clone();
        Ok(QuoteLine {
            ticks: Box::pin(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|t| (t, rx)) })),
            cancel: Box::new(move || {
                Box::pin(async move {
                    calls.lock().unwrap().push(("cancel", con_id));
                })
            }),
        })
    }

    async fn trade_stream(&self, con_id: i64, _sec_type: SecType, _exchange: &str) -> Result<TradeLine, TwsError> {
        self.up()?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.trade_lines.lock().unwrap().insert(con_id, tx);
        self.line_calls.lock().unwrap().push(("trades", con_id));
        let calls = self.line_calls.clone();
        Ok(TradeLine {
            trades: Box::pin(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|t| (t, rx)) })),
            cancel: Box::new(move || {
                Box::pin(async move {
                    calls.lock().unwrap().push(("cancel trades", con_id));
                })
            }),
        })
    }

    async fn ping(&self) -> Result<(), TwsError> {
        if self.ping_hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.up()?;
        if let Some(e) = self.ping_error.lock().unwrap().clone() {
            return Err(TwsError::Other(e));
        }
        self.pings.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn events(&self) -> broadcast::Receiver<TwsEvent> {
        self.events_tx.subscribe()
    }

    fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn shutdown(&self) {
        self.set_connected(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_build_stp_orders_with_the_stop_in_aux_price() {
        let stp = tws_order(Action::Sell, 5.0, OrderKind::Stp(95.0)).unwrap();
        assert_eq!((stp.order_type.as_str(), stp.aux_price, stp.limit_price), ("STP", Some(95.0), None));
        let lmt = tws_order(Action::Sell, 5.0, OrderKind::StpLmt { stop: 95.0, limit: 94.0 }).unwrap();
        assert_eq!((lmt.order_type.as_str(), lmt.aux_price, lmt.limit_price), ("STP LMT", Some(95.0), Some(94.0)));
        assert_eq!(order_kind(&stp), OrderKind::Stp(95.0));
        assert_eq!(order_kind(&lmt), OrderKind::StpLmt { stop: 95.0, limit: 94.0 });
    }

    #[test]
    fn a_half_priced_or_unknown_order_is_not_read_as_market() {
        let no_aux = Order { order_type: "STP".into(), aux_price: None, ..Order::default() };
        let trail = Order { order_type: "TRAIL".into(), aux_price: Some(1.0), ..Order::default() };
        assert_eq!((order_kind(&no_aux), order_kind(&trail)), (OrderKind::Other, OrderKind::Other));
        assert_eq!(order_kind(&order_builder::market_order(Action::Buy, 1.0)), OrderKind::Mkt);
        assert!(tws_order(Action::Buy, 1.0, OrderKind::Other).is_err());
    }

    #[test]
    fn futures_history_uses_all_hours() {
        use ibapi::market_data::TradingHours;
        assert_eq!(history_hours(SecType::Fut), TradingHours::Extended);
        assert_eq!(history_hours(SecType::Stk), TradingHours::Regular);
        assert_eq!(history_hours(SecType::Opt), TradingHours::Regular);
    }

    #[tokio::test]
    async fn fake_tws_hands_out_increasing_ids() {
        let fake = FakeTws::new();
        assert_eq!(fake.next_order_id().await.unwrap(), 100);
        assert_eq!(fake.next_order_id().await.unwrap(), 101);
    }

    #[tokio::test]
    async fn fake_tws_refuses_when_disconnected_and_records_orders() {
        let fake = FakeTws::new();
        fake.set_connected(false);
        assert_eq!(fake.cancel(7).await, Err(TwsError::NotConnected));
        fake.set_connected(true);
        fake.cancel(7).await.unwrap();
        assert_eq!(*fake.cancelled.lock().unwrap(), vec![7]);
    }

    #[test]
    fn execution_times_convert_their_zone_to_utc() {
        let utc = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        // November: New York is on EST (UTC-5).
        assert_eq!(parse_exec_time("20261110  14:30:05 America/New_York"), Some(utc("2026-11-10T19:30:05Z")));
        // July: EDT (UTC-4).
        assert_eq!(parse_exec_time("20260710  14:30:05 America/New_York"), Some(utc("2026-07-10T18:30:05Z")));
        // Zone-less forms are UTC.
        assert_eq!(parse_exec_time("20261110 14:30:05"), Some(utc("2026-11-10T14:30:05Z")));
        assert_eq!(parse_exec_time("20261110-14:30:05"), Some(utc("2026-11-10T14:30:05Z")));
        // Garbage and unknown zones are None (the caller warns and falls back).
        assert_eq!(parse_exec_time("soon"), None);
        assert_eq!(parse_exec_time("20261110  14:30:05 Mars/Olympus"), None);
    }

    #[test]
    fn delayed_tick_types_map_as_delayed() {
        use ibapi::contracts::tick_types::TickType as T;
        use ibapi::market_data::realtime::{TickPrice, TickSize};
        let price = |tick_type, price| TickTypes::Price(TickPrice { tick_type, price, ..Default::default() });
        let v = |field, value, delayed| vec![TwsTick::Value { field, value, delayed }];
        assert_eq!(to_tws_ticks(&price(T::Bid, 10.5)), v(TickField::Bid, 10.5, false));
        assert_eq!(to_tws_ticks(&price(T::DelayedAsk, 10.6)), v(TickField::Ask, 10.6, true));
        assert_eq!(to_tws_ticks(&price(T::DelayedLast, 10.55)), v(TickField::Last, 10.55, true));
        assert_eq!(to_tws_ticks(&TickTypes::Size(TickSize { tick_type: T::DelayedBidSize, size: 300.0 })), v(TickField::BidSize, 300.0, true));
        assert_eq!(to_tws_ticks(&price(T::Bid, -1.0)), vec![TwsTick::Cleared { field: TickField::Bid }], "IBKR's -1: no bid now");
        assert_eq!(to_tws_ticks(&price(T::DelayedAsk, 0.0)), vec![TwsTick::Cleared { field: TickField::Ask }]);
        assert!(to_tws_ticks(&price(T::Last, -1.0)).is_empty(), "a last trade is not undone");
        assert!(to_tws_ticks(&price(T::High, 11.0)).is_empty());
        assert_eq!(to_tws_ticks(&TickTypes::MarketDataType(MarketDataType::Delayed)), vec![TwsTick::DataType { delayed: true }]);
        assert_eq!(to_tws_ticks(&TickTypes::MarketDataType(MarketDataType::Realtime)), vec![TwsTick::DataType { delayed: false }]);
    }

    #[test]
    fn the_message_budget_is_under_ibkrs_limit() {
        assert!(MESSAGES_PER_SECOND < 50, "IBKR rejects past 50 messages a second");
    }

    #[test]
    fn a_daily_close_is_only_the_sessions_own_bar() {
        let d = |day| NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
        let bars = [(d(20), 100.0), (d(23), 101.5)];
        assert_eq!(session_bar(&bars, d(23)), Some(101.5));
        assert_eq!(session_bar(&bars, d(22)), None, "a Sunday has no bar; Friday's is not its close");
        assert_eq!(close_kind(SecType::Fut), CloseKind::Settlement);
        assert_eq!(close_kind(SecType::Stk), CloseKind::OfficialClose);
        assert_eq!(close_kind(SecType::Opt), CloseKind::OfficialClose);
    }

    #[test]
    fn open_and_completed_reports_read_quantities_differently() {
        // Open: total_quantity is the full size; 4 of 10 filled.
        assert_eq!(order_quantities(false, 10.0, 4.0, None), (10.0, 4.0, 6.0, 0.0));
        // Completed: total_quantity is what was left unfilled; ordered = total + filled.
        assert_eq!(order_quantities(true, 0.0, 10.0, None), (10.0, 10.0, 0.0, 0.0));
        assert_eq!(order_quantities(true, 6.0, 4.0, None), (10.0, 4.0, 6.0, 0.0));
        // An OrderStatus row wins for fills and price.
        assert_eq!(order_quantities(false, 10.0, 0.0, Some((4.0, 6.0, Some(9.5)))), (10.0, 4.0, 6.0, 9.5));
    }

    fn fut(con_id: i64, local: &str) -> TwsContract {
        TwsContract {
            con_id,
            symbol: "ES".into(),
            exchange: "CME".into(),
            primary_exchange: String::new(),
            currency: "USD".into(),
            min_tick: 0.25,
            lot_size: None,
            name: "E-mini S&P 500".into(),
            isin: None,
            sec_type: SecType::Fut,
            local_symbol: local.into(),
            multiplier: 50.0,
            last_trade: None,
            last_trade_at: None,
            strike: None,
            right: None,
        }
    }

    #[tokio::test]
    async fn fut_query_asks_for_fut_on_cme() {
        let fake = FakeTws::new();
        fake.add_contract(fut(1, "ESZ6"));
        fake.add_contract(fut(2, "ESH7"));
        let q = ContractQuery { symbol: Some("ES".into()), exchange: Some("CME".into()), sec_type: Some(SecType::Fut), ..Default::default() };
        let found = fake.contract_details(&q).await.unwrap();
        assert_eq!(found.iter().map(|c| c.local_symbol.as_str()).collect::<Vec<_>>(), ["ESZ6", "ESH7"]);
        assert!(found.iter().all(|c| c.sec_type == SecType::Fut));
        // A stock query does not see futures.
        let stk = ContractQuery { symbol: Some("ES".into()), ..Default::default() };
        assert!(fake.contract_details(&stk).await.unwrap().is_empty());
    }

    #[test]
    fn last_trade_converts_contract_zone_to_utc() {
        let utc = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(last_trade_instant("20261218", Some("08:30"), "US/Central"), Some(utc("2026-12-18T14:30:00Z")));
        assert_eq!(last_trade_instant("20261218", None, "US/Central"), None);
        assert_eq!(last_trade_instant("202612", Some("08:30"), "US/Central"), None);
        assert_eq!(last_trade_instant("20261218", Some("08:30"), "Mars/Olympus"), None);
    }

    #[test]
    fn a_bag_names_its_root_and_carries_directional_legs() {
        let o = TwsOrder {
            order_id: 1,
            con_id: 0,
            symbol: "ES".into(),
            exchange: "CME".into(),
            primary_exchange: String::new(),
            currency: "USD".into(),
            action: Side::Buy,
            qty: 4.0,
            order_type: OrderKind::Lmt(-1.25),
            tif: Tif::Day,
            order_ref: "p".into(),
            account: "DU1".into(),
            sec_type: SecType::Bag,
            legs: vec![TwsLeg { con_id: 11, ratio: 1, buy: false }, TwsLeg { con_id: 22, ratio: 1, buy: true }],
            link: Default::default(),
        };
        let c = bag_contract(&o).unwrap();
        assert_eq!(c.security_type.as_str(), "BAG");
        assert_eq!((c.symbol.to_string(), c.exchange.to_string(), c.currency.to_string(), c.contract_id), ("ES".into(), "CME".into(), "USD".into(), 0));
        let legs: Vec<_> = c.combo_legs.iter().map(|l| (l.contract_id, l.ratio, l.action, l.exchange.as_str())).collect();
        assert_eq!(legs, vec![(11, 1, LegAction::Sell, "CME"), (22, 1, LegAction::Buy, "CME")]);
    }

    #[test]
    fn ib_contract_for_fut_uses_exchange_not_smart() {
        let c = ib_contract(1, SecType::Fut, "CME", "", "USD").unwrap();
        assert_eq!(c.security_type.as_str(), "FUT");
        assert_eq!(c.exchange.to_string(), "CME");
        let s = ib_contract(265598, SecType::Stk, "SMART", "NASDAQ", "USD").unwrap();
        assert_eq!(s.security_type.as_str(), "STK");
    }

    #[test]
    fn last_trade_from_reads_time_from_either_source() {
        let utc = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        // Time in last_trade_time, zone from the contract details.
        assert_eq!(last_trade_from("20261218", "08:30", "US/Central"), (Some(d), Some(utc("2026-12-18T14:30:00Z"))));
        // Time and zone inside the date string.
        assert_eq!(last_trade_from("20261218 08:30:00 America/Chicago", "", "UTC"), (Some(d), Some(utc("2026-12-18T14:30:00Z"))));
        // Date only: no instant.
        assert_eq!(last_trade_from("20261218", "", "US/Central"), (Some(d), None));
        // A bare contract month has no day.
        assert_eq!(last_trade_from("202612", "", "US/Central"), (None, None));
    }

    #[test]
    fn derivative_without_multiplier_is_skipped_stock_defaults_to_one() {
        let mut c = ib_contract(1, SecType::Fut, "CME", "", "USD").unwrap();
        assert!(to_tws_contract(&c, 0.25, None, String::new(), None, "", "").is_none());
        c.multiplier = "abc".into();
        assert!(to_tws_contract(&c, 0.25, None, String::new(), None, "", "").is_none());
        c.multiplier = "50".into();
        assert_eq!(to_tws_contract(&c, 0.25, None, String::new(), None, "", "").unwrap().multiplier, 50.0);
        let stk = ib_contract(2, SecType::Stk, "SMART", "NASDAQ", "USD").unwrap();
        assert_eq!(to_tws_contract(&stk, 0.01, None, String::new(), None, "", "").unwrap().multiplier, 1.0);
    }

    #[test]
    fn sec_type_round_trips() {
        for t in [SecType::Stk, SecType::Fut, SecType::Opt, SecType::Bag] {
            assert_eq!(SecType::parse(t.as_ibkr()), Some(t));
        }
        assert_eq!(SecType::parse("BAG"), Some(SecType::Bag));
        assert_eq!(SecType::parse("CASH"), None);
        assert_eq!(pick_local("ESZ6", "ES"), "ESZ6");
        assert_eq!(pick_local("", "AAPL"), "AAPL");
    }

    #[test]
    fn con_ids_beyond_i32_are_refused() {
        assert_eq!(con_id_i32(265598), Ok(265598));
        assert!(matches!(con_id_i32(i64::from(i32::MAX) + 1), Err(TwsError::Other(_))));
    }
}
