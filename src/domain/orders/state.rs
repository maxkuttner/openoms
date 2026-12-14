use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    Market,
    Limit,
    Stop,
    StopLimit,
    /// Always synthetic: the OMS holds it and moves its stop price.
    TrailingStop,
}

impl OrderType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Market => "market",
            Self::Limit => "limit",
            Self::Stop => "stop",
            Self::StopLimit => "stop_limit",
            Self::TrailingStop => "trailing_stop",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimeInForce {
    Day,
    Gtc,
    Ioc,
    Fok,
}

impl TimeInForce {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Gtc => "gtc",
            Self::Ioc => "ioc",
            Self::Fok => "fok",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Submitted,
    Routed,
    PartiallyFilled,
    Filled,
    Rejected,
    Canceled,
    Expired,
    Suspended,
    /// A synthetic stop: open, held by the OMS, not at a venue.
    Armed,
    /// Held for a second person: stored, not routed, open.
    PendingApproval,
}

impl OrderStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Routed => "routed",
            Self::PartiallyFilled => "partially_filled",
            Self::Filled => "filled",
            Self::Rejected => "rejected",
            Self::Canceled => "canceled",
            Self::Expired => "expired",
            Self::Suspended => "suspended",
            Self::Armed => "armed",
            Self::PendingApproval => "pending_approval",
        }
    }
}

impl OrderStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::Rejected | Self::Canceled | Self::Expired
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, utoipa::ToSchema)]
pub struct OrderAggregateState {
    pub order_id: String,
    pub client_order_id: String,
    pub portfolio_id: String,
    pub account_id: String,
    pub instrument_id: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub time_in_force: TimeInForce,
    pub limit_price: Option<f64>,
    /// Trigger price of a stop or stop-limit order. None for market and limit.
    #[serde(default)]
    pub stop_price: Option<f64>,
    pub original_qty: f64,
    pub leaves_qty: f64,
    pub cum_qty: f64,
    pub avg_px: Option<f64>,
    pub status: OrderStatus,
    pub resume_to_status: Option<OrderStatus>,
    pub version: i64,
    /// Venue-originated order (opened by `order_observed`; from a row: derived
    /// from `origin = 'EXTERNAL'`, never persisted separately). Its status is
    /// the venue's, so fills are still accepted on a terminal status until
    /// booked cum reaches quantity.
    #[serde(default)]
    pub observed: bool,
    /// The OMS holds this stop (it is not at a venue).
    #[serde(default)]
    pub synthetic: bool,
    /// Trailing stop distance, in price units. At most one of amount and percent.
    #[serde(default)]
    pub trail_amount: Option<f64>,
    #[serde(default)]
    pub trail_percent: Option<f64>,
    /// Best price seen since arming. Set by the stop watcher.
    #[serde(default)]
    pub trail_ref: Option<f64>,
    #[serde(default)]
    pub armed_at: Option<DateTime<Utc>>,
    /// The order may only shrink the position at the venue.
    #[serde(default)]
    pub reduce_only: bool,
    /// The order must rest on the book (maker only).
    #[serde(default)]
    pub post_only: bool,
}
