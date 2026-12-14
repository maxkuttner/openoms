use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::state::{OrderSide, OrderStatus, OrderType, TimeInForce};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, utoipa::ToSchema)]
pub struct SubmitOrder {
    pub order_id: String,
    pub client_order_id: String,
    pub portfolio_id: String,
    pub account_id: String,
    pub instrument_id: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub time_in_force: TimeInForce,
    pub limit_price: Option<f64>,
    /// Trigger price of a stop or stop-limit order.
    #[serde(default)]
    pub stop_price: Option<f64>,
    /// Trailing stop distance: exactly one of amount and percent.
    #[serde(default)]
    pub trail_amount: Option<f64>,
    #[serde(default)]
    pub trail_percent: Option<f64>,
    pub quantity: f64,
    /// The roll (or other multi-leg) order this one is a leg of.
    #[serde(default)]
    pub parent_order_id: Option<String>,
    /// The limit is a net spread price (a roll's parent order): any finite
    /// value, zero or negative included. Set by the OMS only (a roll); this
    /// internal command is not in the API schema (no endpoint takes it).
    #[serde(default)]
    pub spread_price: bool,
    /// The order may only shrink the position at the venue.
    #[serde(default)]
    pub reduce_only: bool,
    /// The order must rest on the book: limit orders, good till canceled or day.
    #[serde(default)]
    pub post_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplaceOrder {
    pub order_id: String,
    pub new_limit_price: Option<f64>,
    pub new_quantity: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, utoipa::ToSchema)]
pub struct CancelOrder {
    pub order_id: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SuspendOrder {
    pub order_id: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReleaseOrder {
    pub order_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReceiveExecutionReport {
    pub order_id: String,
    pub report: ExecutionReport,
}

// An execution report is a command you get from a broker or an outside venue.
// We as the OMS try to ingest this command.
// Example: An exchange sends a confirmation that an order was filled or the OMS polls / uses a
// websocket to find out that an order was filled or rejected.
// In any case, the OMS shall the issue an event
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionReport {
    Fill {
        execution_id: String,
        fill_qty: f64,
        fill_price: f64,
        venue: String,
    },
    Reject {
        reason: String,
        venue: Option<String>,
    },
    Canceled {
        reason: Option<String>,
        venue: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExpireOrder {
    pub order_id: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteOrder {
    pub order_id: String,
    pub venue: String,
    pub external_order_id: String,
}

/// An order the OMS first learns about from the venue (placed outside the OMS,
/// or found by recon). Opens the stream in the venue's status; books no fills:
/// `venue_cum_qty` is informational and the booked cum starts at 0.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObserveOrder {
    pub order_id: String,
    pub client_order_id: String,
    pub portfolio_id: String,
    pub account_id: String,
    pub instrument_id: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub time_in_force: TimeInForce,
    pub limit_price: Option<f64>,
    /// Trigger price of an observed stop or stop-limit order.
    #[serde(default)]
    pub stop_price: Option<f64>,
    pub quantity: f64,
    pub venue: String,
    pub external_order_id: String,
    /// Routed (working) | PartiallyFilled | Filled | Canceled | Expired | Rejected
    /// — a venue "working"/"new" order is observed as `Routed`.
    pub observed_status: OrderStatus,
    pub venue_cum_qty: f64,
    pub venue_created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum OrderCommand {
    SubmitOrder(SubmitOrder),
    RouteOrder(RouteOrder),
    ReplaceOrder(ReplaceOrder),
    CancelOrder(CancelOrder),
    SuspendOrder(SuspendOrder),
    ReleaseOrder(ReleaseOrder),
    ReceiveExecutionReport(ReceiveExecutionReport),
    ExpireOrder(ExpireOrder),
    ObserveOrder(ObserveOrder),
    RecordLegsFilled(RecordLegsFilled),
    ArmOrder(ArmOrder),
    StartAlgo(StartAlgo),
    MoveStop(MoveStop),
    TriggerStop(TriggerStop),
    ReleaseLeg(ReleaseLeg),
    HoldForApproval(HoldForApproval),
    ApproveOrder(ApproveOrder),
    RejectApproval(RejectApproval),
}

/// A trailing stop ratchets: its new stop price and the best price behind it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MoveStop {
    pub order_id: String,
    pub stop_price: f64,
    pub trail_ref: f64,
}

/// The mark crossed the stop: the order turns into a market order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TriggerStop {
    pub order_id: String,
    pub at_price: f64,
}

/// A held exit leg of a bracket is released, sized to what the entry filled.
/// `hold`: the OMS keeps holding it (a synthetic stop); else it goes to the venue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReleaseLeg {
    pub order_id: String,
    pub quantity: f64,
    pub hold: bool,
}

/// A submitted order waits for a second person.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HoldForApproval {
    pub order_id: String,
    pub reason: String,
    pub expires_at: DateTime<Utc>,
}

/// The second person lets the held order go on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApproveOrder {
    pub order_id: String,
    pub approver: String,
}

/// The second person refuses the held order. The caller then cancels it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RejectApproval {
    pub order_id: String,
    pub approver: String,
    pub reason: String,
}

/// The OMS takes a submitted synthetic stop into its own hold.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArmOrder {
    pub order_id: String,
}

/// The OMS takes a submitted algo parent into its own hold. Unlike a stop it is not synthetic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StartAlgo {
    pub order_id: String,
}

/// How far the legs of a multi-leg (parent) order have filled, in the
/// parent's own units: its progress is derived from its leg orders, which
/// book the executions. Not a fill: no position, no fills record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordLegsFilled {
    pub order_id: String,
    pub cum_qty: f64,
    /// Net price per unit: buy-leg average prices minus sell-leg ones.
    pub avg_px: f64,
}
