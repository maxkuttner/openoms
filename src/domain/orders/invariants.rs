/*
Invariants protect the consistency of an aggregate order.
The process is:
command -> check domain invariant -> valid? or not? -> emit event or reject command
*/

use super::errors::{CommandRejection, RejectionCode};
use super::state::{OrderAggregateState, OrderType, TimeInForce};

#[cfg(test)]
pub fn validate_submit(
    quantity: f64,
    order_type: OrderType,
    limit_price: Option<f64>,
) -> Result<(), CommandRejection> {
    validate_priced_submit(quantity, order_type, limit_price, None, false)
}

/// `validate_submit`, where `spread_price` admits a zero or negative limit (a
/// net spread price); it must still be finite.
pub fn validate_priced_submit(
    quantity: f64,
    order_type: OrderType,
    limit_price: Option<f64>,
    stop_price: Option<f64>,
    spread_price: bool,
) -> Result<(), CommandRejection> {
    if !(quantity > 0.0 && quantity.is_finite()) {
        return Err(CommandRejection::new(
            RejectionCode::InvalidQuantity,
            "order quantity must be greater than zero",
        ));
    }

    if matches!(order_type, OrderType::Limit) && spread_price {
        if !limit_price.is_some_and(f64::is_finite) {
            return Err(CommandRejection::new(RejectionCode::InvalidPrice, "limit orders require a finite limit_price"));
        }
        return Ok(());
    }
    if matches!(order_type, OrderType::Limit) && !limit_price.is_some_and(|p| p > 0.0 && p.is_finite()) {
        return Err(CommandRejection::new(
            RejectionCode::InvalidPrice,
            "limit orders require a positive limit_price",
        ));
    }
    validate_trigger_prices(order_type, limit_price, stop_price)
}

/// Stop orders need a positive stop price. Only a stop-limit needs a limit price.
fn validate_trigger_prices(
    order_type: OrderType,
    limit_price: Option<f64>,
    stop_price: Option<f64>,
) -> Result<(), CommandRejection> {
    let positive = |p: Option<f64>| p.is_some_and(|p| p > 0.0 && p.is_finite());
    let bad = |msg: &str| Err(CommandRejection::new(RejectionCode::InvalidPrice, msg));
    match order_type {
        OrderType::Market | OrderType::Limit if stop_price.is_some() => {
            bad("only stop and stop_limit orders take a stop_price")
        }
        OrderType::Market | OrderType::Limit => Ok(()),
        OrderType::Stop if !positive(stop_price) => bad("stop orders require a positive stop_price"),
        OrderType::Stop if limit_price.is_some() => bad("stop orders take no limit_price"),
        OrderType::Stop => Ok(()),
        OrderType::StopLimit if !positive(stop_price) || !positive(limit_price) => {
            bad("stop_limit orders require a positive stop_price and limit_price")
        }
        OrderType::StopLimit => Ok(()),
        OrderType::TrailingStop if stop_price.is_some() || limit_price.is_some() => {
            bad("trailing stops take no stop_price or limit_price")
        }
        OrderType::TrailingStop => Ok(()),
    }
}

/// A trailing stop needs exactly one of amount and percent (percent below 100).
/// No other order type takes either.
pub fn validate_trail(
    order_type: OrderType,
    trail_amount: Option<f64>,
    trail_percent: Option<f64>,
) -> Result<(), CommandRejection> {
    let bad = |msg: &str| Err(CommandRejection::new(RejectionCode::InvalidPrice, msg));
    match (order_type, trail_amount, trail_percent) {
        (OrderType::TrailingStop, Some(a), None) if a > 0.0 && a.is_finite() => Ok(()),
        (OrderType::TrailingStop, None, Some(p)) if p > 0.0 && p < 100.0 => Ok(()),
        (OrderType::TrailingStop, Some(_), Some(_)) => bad("a trailing stop takes trail_amount or trail_percent, not both"),
        (OrderType::TrailingStop, None, None) => bad("a trailing stop needs trail_amount or trail_percent"),
        (OrderType::TrailingStop, _, _) => bad("trail_amount must be positive and trail_percent between 0 and 100"),
        (_, None, None) => Ok(()),
        _ => bad("only trailing stops take trail_amount or trail_percent"),
    }
}

/// Post-only orders rest on the book: a limit order, good till canceled or day.
pub fn validate_post_only(post_only: bool, order_type: OrderType, time_in_force: TimeInForce) -> Result<(), CommandRejection> {
    if !post_only {
        return Ok(());
    }
    if order_type != OrderType::Limit {
        return Err(CommandRejection::new(RejectionCode::CommandNotAllowed, "post-only applies to limit orders only"));
    }
    if !matches!(time_in_force, TimeInForce::Gtc | TimeInForce::Day) {
        return Err(CommandRejection::new(RejectionCode::CommandNotAllowed, "a post-only order rests on the book: use gtc or day"));
    }
    Ok(())
}

pub fn require_existing_order(
    state: &Option<OrderAggregateState>,
) -> Result<&OrderAggregateState, CommandRejection> {
    state.as_ref().ok_or_else(|| {
        CommandRejection::new(RejectionCode::OrderNotFound, "order stream does not exist")
    })
}

#[cfg(test)]
mod finite_tests {
    use super::*;

    #[test]
    fn a_non_finite_quantity_or_price_is_rejected() {
        assert!(validate_submit(f64::NAN, OrderType::Market, None).is_err());
        assert!(validate_submit(f64::INFINITY, OrderType::Market, None).is_err());
        assert!(validate_submit(1.0, OrderType::Limit, Some(f64::NAN)).is_err());
        assert!(validate_submit(1.0, OrderType::Limit, Some(f64::INFINITY)).is_err());
        assert!(validate_submit(1.0, OrderType::Limit, Some(2.0)).is_ok());
    }

    #[test]
    fn a_spread_price_may_be_zero_or_negative_but_not_infinite() {
        assert!(validate_submit(1.0, OrderType::Limit, Some(-1.25)).is_err());
        assert!(validate_priced_submit(1.0, OrderType::Limit, Some(-1.25), None, true).is_ok());
        assert!(validate_priced_submit(1.0, OrderType::Limit, Some(0.0), None, true).is_ok());
        assert!(validate_priced_submit(1.0, OrderType::Limit, Some(f64::NAN), None, true).is_err());
        assert!(validate_priced_submit(1.0, OrderType::Limit, None, None, true).is_err());
        assert!(validate_priced_submit(0.0, OrderType::Limit, Some(1.0), None, true).is_err());
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    fn check(t: OrderType, limit: Option<f64>, stop: Option<f64>) -> bool {
        validate_priced_submit(1.0, t, limit, stop, false).is_ok()
    }

    #[test]
    fn stop_needs_a_positive_stop_price() {
        assert!(check(OrderType::Stop, None, Some(10.0)));
        assert!(!check(OrderType::Stop, None, None));
        assert!(!check(OrderType::Stop, None, Some(0.0)));
        assert!(!check(OrderType::Stop, None, Some(f64::NAN)));
        assert!(!check(OrderType::Stop, Some(9.0), Some(10.0)));
    }

    #[test]
    fn stop_limit_needs_stop_and_limit_price() {
        assert!(check(OrderType::StopLimit, Some(9.0), Some(10.0)));
        assert!(!check(OrderType::StopLimit, None, Some(10.0)));
        assert!(!check(OrderType::StopLimit, Some(9.0), None));
        assert!(!check(OrderType::StopLimit, Some(-9.0), Some(10.0)));
    }

    #[test]
    fn market_and_limit_refuse_a_stop_price() {
        assert!(!check(OrderType::Market, None, Some(10.0)));
        assert!(!check(OrderType::Limit, Some(9.0), Some(10.0)));
        assert!(check(OrderType::Limit, Some(9.0), None));
    }

    #[test]
    fn trailing_needs_exactly_one_of_amount_or_percent() {
        let t = OrderType::TrailingStop;
        assert!(validate_trail(t, Some(2.0), None).is_ok());
        assert!(validate_trail(t, None, Some(5.0)).is_ok());
        assert!(validate_trail(t, None, None).is_err());
        assert!(validate_trail(t, Some(2.0), Some(5.0)).is_err());
        assert!(validate_trail(t, Some(0.0), None).is_err());
        assert!(validate_trail(t, Some(f64::NAN), None).is_err());
        assert!(validate_trail(t, None, Some(100.0)).is_err());
        assert!(validate_trail(t, None, Some(0.0)).is_err());
        assert!(validate_trail(OrderType::Stop, Some(2.0), None).is_err());
        assert!(validate_trail(OrderType::Limit, None, None).is_ok());
    }

    #[test]
    fn a_trailing_stop_takes_no_stop_or_limit_price() {
        assert!(check(OrderType::TrailingStop, None, None));
        assert!(!check(OrderType::TrailingStop, None, Some(10.0)));
        assert!(!check(OrderType::TrailingStop, Some(9.0), None));
    }
}

#[cfg(test)]
mod post_only_tests {
    use super::*;

    #[test]
    fn post_only_needs_a_resting_limit_order() {
        assert!(validate_post_only(false, OrderType::Market, TimeInForce::Ioc).is_ok());
        assert!(validate_post_only(true, OrderType::Limit, TimeInForce::Gtc).is_ok());
        assert!(validate_post_only(true, OrderType::Limit, TimeInForce::Day).is_ok());
        assert_eq!(validate_post_only(true, OrderType::Market, TimeInForce::Day).unwrap_err().message, "post-only applies to limit orders only");
        assert!(validate_post_only(true, OrderType::Limit, TimeInForce::Ioc).is_err());
        assert!(validate_post_only(true, OrderType::StopLimit, TimeInForce::Gtc).is_err());
    }
}

