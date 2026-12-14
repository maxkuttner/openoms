use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::fees::FeeEffect;
use super::state::{OrderSide, OrderStatus, OrderType, TimeInForce};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OrderEventType {
    OrderSubmitted,
    OrderRejected,
    OrderRouted,
    OrderAmended,
    OrderCanceled,
    CancelRejected,
    OrderPartiallyFilled,
    OrderFilled,
    OrderExpired,
    OrderSuspended,
    OrderReleased,
    OrderFeeCharged,
    OrderObserved,
    OrderLegsFilled,
    StopArmed,
    AlgoStarted,
    StopMoved,
    StopTriggered,
    LegReleased,
    ComplianceChecked,
    ApprovalRequested,
    ApprovalGranted,
    ApprovalRejected,
}

impl OrderEventType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OrderSubmitted => "order_submitted",
            Self::OrderRejected => "order_rejected",
            Self::OrderRouted => "order_routed",
            Self::OrderAmended => "order_amended",
            Self::OrderCanceled => "order_canceled",
            Self::CancelRejected => "cancel_rejected",
            Self::OrderPartiallyFilled => "order_partially_filled",
            Self::OrderFilled => "order_filled",
            Self::OrderExpired => "order_expired",
            Self::OrderSuspended => "order_suspended",
            Self::OrderReleased => "order_released",
            Self::OrderFeeCharged => "order_fee_charged",
            Self::OrderObserved => "order_observed",
            Self::OrderLegsFilled => "order_legs_filled",
            Self::StopArmed => "stop_armed",
            Self::AlgoStarted => "algo_started",
            Self::StopMoved => "stop_moved",
            Self::StopTriggered => "stop_triggered",
            Self::LegReleased => "leg_released",
            Self::ComplianceChecked => "compliance_checked",
            Self::ApprovalRequested => "approval_requested",
            Self::ApprovalGranted => "approval_granted",
            Self::ApprovalRejected => "approval_rejected",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum OrderEventPayload {
    OrderSubmitted {
        client_order_id: String,
        portfolio_id: String,
        account_id: String,
        instrument_id: String,
        side: OrderSide,
        order_type: OrderType,
        time_in_force: TimeInForce,
        limit_price: Option<f64>,
        /// Absent on market and limit orders, so their payload is unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_price: Option<f64>,
        /// Trailing stops only: exactly one is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trail_amount: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trail_percent: Option<f64>,
        quantity: f64,
        /// Set on a leg of a multi-leg order (a futures roll): the parent order.
        /// Absent on every ordinary order, so their payload is unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_order_id: Option<String>,
        /// Absent unless set, so other orders' payload is unchanged.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reduce_only: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        post_only: bool,
    },
    /// The OMS holds the stop from this moment.
    StopArmed {
        armed_at: DateTime<Utc>,
    },
    /// The OMS holds the algo parent from this moment. Its children go out over the window.
    AlgoStarted {
        started_at: DateTime<Utc>,
    },
    /// A trailing stop ratcheted. `previous` is None on the first move.
    StopMoved {
        previous: Option<f64>,
        new: f64,
        trail_ref: f64,
    },
    /// The mark crossed the stop. The order is now a market order.
    StopTriggered {
        at_price: f64,
    },
    /// A held bracket exit leg takes its size from the entry's fills.
    LegReleased {
        quantity: f64,
        hold: bool,
    },
    /// The pre-trade compliance rules that applied to the order, and what they decided.
    /// `decision` is `pass`, or `hold: <reason>` when the order waits for approval.
    ComplianceChecked {
        decision: String,
        rules: Vec<String>,
    },
    /// The order waits for a second person until `expires_at`.
    ApprovalRequested {
        reason: String,
        expires_at: DateTime<Utc>,
    },
    ApprovalGranted {
        approver: String,
    },
    ApprovalRejected {
        approver: String,
        reason: String,
    },
    OrderRejected {
        reason: String,
    },
    OrderRouted {
        venue: String,
        external_order_id: String,
    },
    OrderAmended {
        previous_limit_price: Option<f64>,
        new_limit_price: Option<f64>,
        previous_quantity: f64,
        new_quantity: f64,
    },
    OrderCanceled {
        reason: Option<String>,
    },
    CancelRejected {
        reason: String,
    },
    OrderPartiallyFilled {
        execution_id: String,
        fill_qty: f64,
        fill_price: f64,
        cum_qty: f64,
        leaves_qty: f64,
        avg_px: f64,
        venue: String,
    },
    OrderFilled {
        execution_id: String,
        fill_qty: f64,
        fill_price: f64,
        cum_qty: f64,
        leaves_qty: f64,
        avg_px: f64,
        venue: String,
    },
    OrderExpired {
        reason: Option<String>,
    },
    OrderSuspended {
        reason: Option<String>,
        resume_to_status: OrderStatus,
    },
    OrderReleased {
        resumed_to_status: OrderStatus,
    },
    OrderFeeCharged {
        fee_id: String,
        execution_id: Option<String>,
        amount: f64,
        currency: String,
        effect: FeeEffect,
    },
    /// A multi-leg (parent) order's progress, derived from its leg orders'
    /// fills. Status-only: not a fill (positions and the fills topic read
    /// `order_partially_filled` / `order_filled` only).
    OrderLegsFilled {
        cum_qty: f64,
        leaves_qty: f64,
        /// Net price per unit: buy-leg average prices minus sell-leg ones.
        avg_px: f64,
    },
    /// Stream opened from the venue's view of an order; books no fills.
    OrderObserved {
        client_order_id: String,
        portfolio_id: String,
        account_id: String,
        instrument_id: String,
        side: OrderSide,
        order_type: OrderType,
        time_in_force: TimeInForce,
        limit_price: Option<f64>,
        /// Absent on market and limit orders, and on events from before stops.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_price: Option<f64>,
        quantity: f64,
        venue: String,
        external_order_id: String,
        observed_status: OrderStatus,
        venue_cum_qty: f64,
        venue_created_at: Option<DateTime<Utc>>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderDomainEvent {
    pub event_id: String,
    pub event_type: OrderEventType,
    pub order_id: String,
    pub timestamp: DateTime<Utc>,
    pub actor: String,
    pub payload: OrderEventPayload,
    pub version: i64,
    pub status_after: OrderStatus,
    /// When it happened at the venue (trade time for fills); None when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_observed_event_from_before_stops_still_replays() {
        let old = serde_json::json!({
            "event_type": "order_observed", "client_order_id": "c", "portfolio_id": "p", "account_id": "a",
            "instrument_id": "1", "side": "buy", "order_type": "limit", "time_in_force": "gtc",
            "limit_price": 1.0, "quantity": 2.0, "venue": "BINANCE", "external_order_id": "x",
            "observed_status": "routed", "venue_cum_qty": 0.0, "venue_created_at": null
        });
        let p: OrderEventPayload = serde_json::from_value(old).unwrap();
        assert!(matches!(p, OrderEventPayload::OrderObserved { stop_price: None, .. }));
        let back = serde_json::to_value(&p).unwrap();
        assert!(back.get("stop_price").is_none());
    }

    #[test]
    fn a_submitted_event_carries_the_flags_only_when_set() {
        let plain = serde_json::json!({
            "event_type": "order_submitted", "client_order_id": "c", "portfolio_id": "p", "account_id": "a",
            "instrument_id": "1", "side": "sell", "order_type": "limit", "time_in_force": "gtc",
            "limit_price": 1.0, "quantity": 2.0
        });
        let p: OrderEventPayload = serde_json::from_value(plain.clone()).unwrap();
        assert!(matches!(p, OrderEventPayload::OrderSubmitted { reduce_only: false, post_only: false, .. }));
        assert_eq!(serde_json::to_value(&p).unwrap(), plain);
        let mut flagged = plain;
        flagged["reduce_only"] = true.into();
        let p: OrderEventPayload = serde_json::from_value(flagged.clone()).unwrap();
        assert_eq!(serde_json::to_value(&p).unwrap(), flagged);
    }
}
