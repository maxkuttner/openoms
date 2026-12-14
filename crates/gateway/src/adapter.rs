//! Order side of a connector: the `BrokerAdapter` trait and its registry.
//! The core routes every order through the registry.

use std::collections::HashMap;
use std::sync::Arc;

use dataprovider::InstrumentDef;


/// An order request that does not depend on the broker.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokerOrderRequest {
    /// Our order UUID. We send it as the client order id, so the broker echoes it on updates.
    pub order_id: String,
    /// The broker's symbol, from `broker_instrument` (for example "AAPL" on Alpaca).
    pub symbol: String,
    /// The broker's own instrument id, from `broker_instrument` (Alpaca asset UUID, IBKR conId).
    /// Routing prefers it over `symbol`, because it survives ticker renames.
    pub native_id: Option<String>,
    pub quantity: f64,
    pub side: String,       // "buy" | "sell"
    pub order_type: String, // "market" | "limit" | "stop" | "stop_limit"
    pub time_in_force: String,
    pub limit_price: Option<f64>,
    /// Trigger price of a stop or stop-limit order.
    pub stop_price: Option<f64>,
    /// The broker's account id (`account.external_account_ref`).
    pub external_account_ref: String,
    /// The legs of a multi-leg (combo) order. Empty for a single-instrument order.
    /// Only IBKR TWS routes legs, as one BAG order.
    /// Every other connector refuses legs ([`refuse_legs`]).
    pub legs: Vec<BrokerLeg>,
    /// The order may only shrink the account's position at the venue.
    pub reduce_only: bool,
    /// The order must rest on the book: the venue cancels it rather than let it take liquidity.
    pub post_only: bool,
}

/// One leg of a multi-leg order: the broker's id for the leg, its direction,
/// and its ratio to the order quantity.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokerLeg {
    /// The leg's `broker_instrument.native_id` (an IBKR conId).
    pub native_id: String,
    /// "buy" | "sell". The direction of this leg.
    pub side: String,
    pub ratio: u32,
}

/// A bracket or OCO group that the venue holds as one.
/// Bracket: `orders[0]` is the entry, then the take-profit (a limit), then the stop-loss.
/// OCO: the two orders, one limit and one stop or stop-limit.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokerGroup {
    pub kind: crate::runtime::Contingency,
    pub orders: Vec<BrokerOrderRequest>,
}

/// Refuses a request that has legs.
/// A single-instrument connector calls it, so a combo never goes out as one leg's order.
pub fn refuse_legs(req: &BrokerOrderRequest, connector: &str) -> Result<(), BrokerError> {
    if req.legs.is_empty() {
        Ok(())
    } else {
        Err(BrokerError::BrokerRejected(format!("multi-leg orders are not supported on {connector}")))
    }
}

/// Refuses a reduce-only or post-only request.
/// A connector that does not send these flags calls it, so the order never goes out without them.
pub fn refuse_flags(req: &BrokerOrderRequest, connector: &str) -> Result<(), BrokerError> {
    match (req.reduce_only, req.post_only) {
        (false, false) => Ok(()),
        (true, _) => Err(BrokerError::BrokerRejected(format!("reduce-only orders are not supported on {connector}"))),
        (false, true) => Err(BrokerError::BrokerRejected(format!("post-only orders are not supported on {connector}"))),
    }
}

/// The broker's answer to an accepted order.
pub struct BrokerOrderResponse {
    /// The broker's id for the order. We store it in the `OrderRouted` event.
    pub external_order_id: String,
}

/// One entry in a broker's tradeable catalog.
/// It holds the canonical Symbol@Venue instrument record
/// (`public.instrument` / `instrument_derivative`)
/// and the broker's routing handle (`public.broker_instrument`).
/// Broker sync creates both rows from it in one pass.
/// So the broker is the source of the instrument.
/// [`InstrumentProvider::list_instruments`] returns these.
///
/// `definition.native_id` holds the broker's permanent id when the broker has one.
/// For example, equities on Alpaca use the asset UUID.
/// Options have none and route by symbol.
pub struct BrokerInstrument {
    /// The canonical instrument definition (master catalog fields).
    pub definition: InstrumentDef,
    /// The symbol the broker uses for order entry. Usually equals `definition.symbol`.
    /// It is separate because some brokers route by a different symbol.
    pub broker_symbol: String,
    /// The broker's exchange label for the routing handle, if it has one.
    pub broker_exchange: Option<String>,
    pub is_tradeable: bool,
    pub min_quantity: Option<f64>,
    pub max_quantity: Option<f64>,
    pub min_notional: Option<f64>,
    pub max_notional: Option<f64>,
}

/// A connector that can list its own tradeable catalog.
/// `oms setup sync-broker` uses it to seed the master instrument catalog from the broker.
/// A connector with no catalog endpoint (for example the IBKR stub) does not implement it.
#[async_trait::async_trait]
pub trait InstrumentProvider: Send + Sync {
    /// The broker's tradeable catalog: equities or spot pairs, with routing handles.
    /// It does not list option chains. Contract sources (`md::contracts`) list those on demand.
    async fn list_instruments(&self) -> Result<Vec<BrokerInstrument>, BrokerError>;
}

#[derive(Debug)]
pub enum BrokerError {
    Network(String),
    BrokerRejected(String),
    NotConfigured(String),
    /// The venue has no order by that id.
    NoSuchOrder(String),
}

/// Classifies a failed HTTP answer.
/// A 5xx or 429 does not show whether the venue took the request, because it may have run it.
/// So it is `Network`, not a rejection.
pub fn http_failure(status: u16, body: String) -> BrokerError {
    if status >= 500 || status == 429 {
        BrokerError::Network(format!("HTTP {status}: {body}"))
    } else {
        BrokerError::BrokerRejected(body)
    }
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BrokerError::Network(msg) => write!(f, "network error: {msg}"),
            BrokerError::BrokerRejected(msg) => write!(f, "broker rejected: {msg}"),
            BrokerError::NotConfigured(msg) => write!(f, "not configured: {msg}"),
            BrokerError::NoSuchOrder(msg) => write!(f, "no such order: {msg}"),
        }
    }
}

impl std::error::Error for BrokerError {}

/// The wire protocol of a broker connection.
/// The setting `{BROKER}_{ENV}_TRANSPORT=fix|rest` chooses it per `(broker, environment)`.
/// The code never guesses it from the credentials.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    /// REST order entry and a WebSocket fill stream (Alpaca, Binance-WS).
    Rest,
    /// One FIX session for order entry and execution reports.
    Fix,
}

impl Transport {
    /// Reads `{prefix}_TRANSPORT` (for example `BINANCE_PAPER_TRANSPORT`).
    /// Returns `default` when the variable is unset or unknown.
    /// `rest`, `ws` and `websocket` give Rest. `fix` gives Fix.
    pub fn from_env(prefix: &str, default: Transport) -> Transport {
        match std::env::var(format!("{prefix}_TRANSPORT"))
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("fix") => Transport::Fix,
            Some("rest") | Some("ws") | Some("websocket") => Transport::Rest,
            _ => default,
        }
    }
}

/// The order interface that every connector implements.
#[async_trait::async_trait]
pub trait BrokerAdapter: Send + Sync {
    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError>;
    /// Sends a group as one. Returns one response per order of the group, in its order.
    /// The venue takes all of it or none. The default refuses:
    /// only a connector that lists the group in `native_contingencies` overrides it.
    async fn submit_group(&self, _group: &BrokerGroup) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
        Err(BrokerError::BrokerRejected("this connector does not hold bracket or OCO groups".into()))
    }
    /// `symbol` is the broker's symbol for the order.
    /// Venues that scope cancels by symbol (Binance) need it. Others (Alpaca) ignore it.
    async fn cancel_order(&self, external_order_id: &str, symbol: &str) -> Result<(), BrokerError>;
    /// The orders that are open at the broker now.
    /// The default returns `NotConfigured`, for connectors that cannot list them.
    async fn open_orders(&self) -> Result<Vec<crate::contract::BrokerOpenOrder>, BrokerError> {
        Err(BrokerError::NotConfigured(
            "open-order snapshot not supported by this adapter".to_string(),
        ))
    }

    /// The current state of one order at the broker.
    /// Recon uses it for an OMS order that left the open-order snapshot.
    /// - `client_order_id`: our order UUID. FIX matches the reply on `ClOrdID`.
    /// - `external_order_id`: the broker's id. REST venues look the order up by it.
    /// - `symbol`: needed by venues that scope order lookups by symbol (Binance).
    async fn order_status(
        &self,
        _client_order_id: &str,
        _external_order_id: &str,
        _symbol: &str,
    ) -> Result<crate::contract::BrokerOrderState, BrokerError> {
        Err(BrokerError::NotConfigured(
            "order status not supported by this adapter".to_string(),
        ))
    }

    /// The account's margin at the venue: collateral, margin in use and each position's leverage.
    /// The default is `None`: the venue has no margin account (cash and spot venues).
    async fn margin(&self, _account_ref: &str) -> Result<Option<crate::margin::VenueMargin>, BrokerError> {
        Ok(None)
    }

    /// How much of `symbol` the account can buy or sell now, at its leverage on that symbol.
    /// Order entry refuses an order above it. The default is `None`: no limit is known.
    async fn order_capacity(&self, _account_ref: &str, _symbol: &str) -> Result<Option<crate::margin::OrderCapacity>, BrokerError> {
        Ok(None)
    }

    /// The contracts this broker can list (option chains, futures months) on this connection.
    /// The default is `None`: the broker lists none.
    fn contract_source(&self) -> Option<Arc<dyn crate::md::contracts::ContractSource>> {
        None
    }

    /// How this broker trades contracts that another connector lists, on this connection.
    /// The default is `None`: the broker routes none.
    fn contract_routing(&self) -> Option<Arc<dyn crate::routing::ContractRouting>> {
        None
    }
}

/// Combines two connectors: `writer` sends orders, `reader` serves recon reads.
/// Binance-FIX uses it. Orders go over FIX.
/// Open-order and order-status reads go over REST, because Binance Spot FIX has no message for them.
/// Each inner connector keeps one job.
/// The split is wiring, not a branch inside either.
pub struct SplitAdapter {
    pub writer: Arc<dyn BrokerAdapter>,
    pub reader: Arc<dyn BrokerAdapter>,
}

#[async_trait::async_trait]
impl BrokerAdapter for SplitAdapter {
    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        self.writer.submit_order(req).await
    }
    /// Groups go over REST: the FIX writer has no group message.
    async fn submit_group(&self, group: &BrokerGroup) -> Result<Vec<BrokerOrderResponse>, BrokerError> {
        self.reader.submit_group(group).await
    }
    async fn cancel_order(&self, external_order_id: &str, symbol: &str) -> Result<(), BrokerError> {
        self.writer.cancel_order(external_order_id, symbol).await
    }
    async fn open_orders(&self) -> Result<Vec<crate::contract::BrokerOpenOrder>, BrokerError> {
        self.reader.open_orders().await
    }
    async fn order_status(
        &self,
        client_order_id: &str,
        external_order_id: &str,
        symbol: &str,
    ) -> Result<crate::contract::BrokerOrderState, BrokerError> {
        self.reader.order_status(client_order_id, external_order_id, symbol).await
    }
    async fn margin(&self, account_ref: &str) -> Result<Option<crate::margin::VenueMargin>, BrokerError> {
        self.reader.margin(account_ref).await
    }
    async fn order_capacity(&self, account_ref: &str, symbol: &str) -> Result<Option<crate::margin::OrderCapacity>, BrokerError> {
        self.reader.order_capacity(account_ref, symbol).await
    }
}

/// Connectors by (broker_code, environment), for example ("ALPACA", "PAPER").
/// Startup builds it once. Code shares it read-only through `Arc`.
pub struct BrokerRegistry {
    adapters: HashMap<(String, String), Arc<dyn BrokerAdapter>>,
}

impl BrokerRegistry {
    pub fn new() -> Self {
        Self { adapters: HashMap::new() }
    }

    /// Every registered (broker_code, environment, connector) entry.
    /// Use it to try an action on all connectors and skip those that lack support.
    /// `get` needs the key up front.
    pub fn iter(&self) -> impl Iterator<Item = (&(String, String), &Arc<dyn BrokerAdapter>)> {
        self.adapters.iter()
    }

    pub fn register(
        &mut self,
        broker_code: &str,
        environment: &str,
        adapter: Arc<dyn BrokerAdapter>,
    ) {
        self.adapters
            .insert((broker_code.to_string(), environment.to_string()), adapter);
    }

    pub fn get(&self, broker_code: &str, environment: &str) -> Option<Arc<dyn BrokerAdapter>> {
        self.adapters
            .get(&(broker_code.to_string(), environment.to_string()))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_5xx_or_429_is_not_a_rejection() {
        assert!(matches!(http_failure(503, "unavailable".into()), BrokerError::Network(_)));
        assert!(matches!(http_failure(429, "slow down".into()), BrokerError::Network(_)));
        assert!(matches!(http_failure(400, "bad qty".into()), BrokerError::BrokerRejected(_)));
    }

    struct Plain;
    #[async_trait::async_trait]
    impl BrokerAdapter for Plain {
        async fn submit_order(&self, _: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
            unreachable!()
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), BrokerError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn default_submit_group_is_refused() {
        let group = BrokerGroup { kind: crate::runtime::Contingency::Oco, orders: vec![] };
        assert!(matches!(Plain.submit_group(&group).await, Err(BrokerError::BrokerRejected(_))));
    }
}
