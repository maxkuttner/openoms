use crate::{
    daily_loss_breached, evaluate, evaluate_portfolio, require_prices, resolve_limits, Exposure,
    Limits, OrderInput, PortfolioInput, PortfolioLimits, PositionNotional, Reject, RiskInput, Side,
    TradingState, Valuation, VenueRules,
};

fn code<T: std::fmt::Debug>(result: Result<T, Reject>) -> String {
    result.expect_err("expected a rejection").code
}

fn order(side: Side, quantity: f64) -> OrderInput {
    OrderInput {
        side,
        quantity,
        limit_price: Some(100.0),
        multiplier: 1.0,
    }
}

fn active_valuation() -> Valuation {
    Valuation {
        order_price: Some(100.0),
        position_price: Some(100.0),
        reference_price: Some(100.0),
    }
}

#[test]
fn opposing_working_orders_do_not_offset() {
    let input = RiskInput {
        order: OrderInput {
            side: Side::Buy,
            quantity: 100.0,
            limit_price: Some(1.0),
            multiplier: 1.0,
        },
        exposure: Exposure {
            position_qty: 0.0,
            working_buy_qty: 100.0,
            working_sell_qty: 100.0,
        },
        limits: Limits {
            max_position_qty: Some(100.0),
            ..Default::default()
        },
        state: TradingState::Active,
        valuation: active_valuation(),
    };

    assert_eq!(code(evaluate(&input)), "max_position_qty");
}

#[test]
fn reducing_cannot_cross_flat() {
    let input = RiskInput {
        order: order(Side::Sell, 11.0),
        exposure: Exposure {
            position_qty: 10.0,
            working_buy_qty: 0.0,
            working_sell_qty: 0.0,
        },
        limits: Limits::default(),
        state: TradingState::Reducing,
        valuation: active_valuation(),
    };

    assert_eq!(code(evaluate(&input)), "trading_reducing");
}

#[test]
fn reducing_reserves_remaining_capacity() {
    let input = RiskInput {
        order: order(Side::Sell, 5.0),
        exposure: Exposure {
            position_qty: 10.0,
            working_buy_qty: 0.0,
            working_sell_qty: 6.0,
        },
        limits: Limits::default(),
        state: TradingState::Reducing,
        valuation: active_valuation(),
    };

    assert_eq!(code(evaluate(&input)), "trading_reducing");
}

#[test]
fn multiplier_applies_once() {
    let mut input = RiskInput {
        order: OrderInput {
            side: Side::Buy,
            quantity: 2.0,
            limit_price: Some(50.0),
            multiplier: 100.0,
        },
        exposure: Exposure::default(),
        limits: Limits {
            max_order_notional: Some(9_999.0),
            ..Default::default()
        },
        state: TradingState::Active,
        valuation: Valuation::default(),
    };

    assert_eq!(code(evaluate(&input)), "max_order_notional");

    input.limits.max_order_notional = Some(10_000.0);
    assert!(evaluate(&input).is_ok());
}

#[test]
fn invalid_inputs_rejected() {
    let mut input = RiskInput {
        order: order(Side::Buy, 1.0),
        exposure: Exposure::default(),
        limits: Limits::default(),
        state: TradingState::Active,
        valuation: active_valuation(),
    };

    input.order.quantity = f64::NAN;
    assert_eq!(code(evaluate(&input)), "invalid_quantity");

    input.order.quantity = f64::INFINITY;
    assert_eq!(code(evaluate(&input)), "invalid_quantity");

    input.order.quantity = -1.0;
    assert_eq!(code(evaluate(&input)), "invalid_quantity");

    input.order.quantity = 1.0;
    input.limits.price_band_pct = Some(5.0);
    input.valuation.reference_price = Some(0.0);
    assert_eq!(code(evaluate(&input)), "invalid_reference_price");
}

#[test]
fn position_valuation_not_candidate_bid() {
    let input = RiskInput {
        order: OrderInput {
            side: Side::Sell,
            quantity: 10.0,
            limit_price: Some(1.0),
            multiplier: 1.0,
        },
        exposure: Exposure {
            position_qty: 10.0,
            working_buy_qty: 0.0,
            working_sell_qty: 0.0,
        },
        limits: Limits {
            max_position_notional: Some(500.0),
            ..Default::default()
        },
        state: TradingState::Active,
        valuation: Valuation {
            order_price: Some(1.0),
            position_price: Some(100.0),
            reference_price: Some(1.0),
        },
    };

    assert_eq!(code(evaluate(&input)), "max_position_notional");
}

#[test]
fn overrides_win_per_field() {
    let defaults = Limits {
        max_order_qty: Some(5.0),
        max_order_notional: Some(100.0),
        max_position_qty: Some(10.0),
        max_position_notional: Some(1_000.0),
        price_band_pct: Some(5.0),
        max_orders_per_sec: Some(3),
    };
    let overrides = Limits {
        max_order_qty: None,
        max_order_notional: Some(50.0),
        max_position_qty: Some(7.0),
        max_position_notional: None,
        price_band_pct: None,
        max_orders_per_sec: Some(1),
    };

    let resolved =
        resolve_limits(&defaults, &overrides, "USDT", VenueRules::default()).expect("valid");

    assert_eq!(resolved.max_order_qty, Some(5.0));
    assert_eq!(resolved.max_order_notional, Some(50.0));
    assert_eq!(resolved.max_position_qty, Some(7.0));
    assert_eq!(resolved.max_position_notional, Some(1_000.0));
    assert_eq!(resolved.price_band_pct, Some(5.0));
    assert_eq!(resolved.max_orders_per_sec, Some(1));
}

const EXEMPT: VenueRules = VenueRules {
    band_exempt: true,
    per_currency_notional: false,
};
const PER_CURRENCY: VenueRules = VenueRules {
    band_exempt: false,
    per_currency_notional: true,
};

#[test]
fn inherited_notional_into_a_non_usd_quote_is_rejected() {
    let defaults = Limits {
        max_order_notional: Some(1_000.0),
        ..Default::default()
    };

    let e =
        resolve_limits(&defaults, &Limits::default(), "EUR", VenueRules::default()).unwrap_err();

    assert_eq!(e.code, "no_notional_limit");
    assert_eq!(e.message, "no notional limit for quote currency EUR");
}

#[test]
fn inherited_notional_into_a_non_usd_quote_is_dropped_on_a_per_currency_venue() {
    let defaults = Limits {
        max_order_qty: Some(3.0),
        max_order_notional: Some(1_000.0),
        max_position_notional: Some(5_000.0),
        ..Default::default()
    };

    let resolved = resolve_limits(&defaults, &Limits::default(), "EUR", PER_CURRENCY)
        .expect("dropped, not rejected");

    assert_eq!(resolved.max_order_notional, None);
    assert_eq!(resolved.max_position_notional, None);
    assert_eq!(resolved.max_order_qty, Some(3.0));
    assert!(resolve_limits(&defaults, &Limits::default(), "USDT", VenueRules::default()).is_ok());
}

#[test]
fn an_explicit_eur_override_applies() {
    let defaults = Limits {
        max_order_notional: Some(1_000.0),
        ..Default::default()
    };
    let overrides = Limits {
        max_order_notional: Some(500.0),
        ..Default::default()
    };

    let resolved =
        resolve_limits(&defaults, &overrides, "EUR", VenueRules::default()).expect("valid");

    assert_eq!(resolved.max_order_notional, Some(500.0));
}

#[test]
fn a_band_exempt_venue_resolves_no_band() {
    let defaults = Limits {
        price_band_pct: Some(5.0),
        ..Default::default()
    };

    assert_eq!(
        resolve_limits(&defaults, &Limits::default(), "USD", EXEMPT)
            .unwrap()
            .price_band_pct,
        None
    );
    assert_eq!(
        resolve_limits(&defaults, &Limits::default(), "USD", VenueRules::default())
            .unwrap()
            .price_band_pct,
        Some(5.0)
    );
}

#[test]
fn explicit_notional_override_is_allowed_for_any_quote() {
    let defaults = Limits {
        max_order_notional: Some(100.0),
        ..Default::default()
    };
    let overrides = Limits {
        max_order_notional: Some(50.0),
        ..Default::default()
    };

    let resolved = resolve_limits(&defaults, &overrides, "BTC", VenueRules::default())
        .expect("own notional limit");

    assert_eq!(resolved.max_order_notional, Some(50.0));
}

#[test]
fn invalid_limits_rejected() {
    let negative = Limits {
        max_order_qty: Some(-1.0),
        ..Default::default()
    };
    assert_eq!(
        code(resolve_limits(
            &negative,
            &Limits::default(),
            "USDT",
            VenueRules::default()
        )),
        "invalid_limits"
    );

    let zero_rate = Limits {
        max_orders_per_sec: Some(0),
        ..Default::default()
    };
    assert_eq!(
        code(resolve_limits(
            &zero_rate,
            &Limits::default(),
            "USDT",
            VenueRules::default()
        )),
        "invalid_limits"
    );
}

fn priceless(limits: Limits, valuation: Valuation, limit_price: Option<f64>) -> RiskInput {
    RiskInput {
        order: OrderInput {
            side: Side::Buy,
            quantity: 1.0,
            limit_price,
            multiplier: 1.0,
        },
        exposure: Exposure::default(),
        limits,
        state: TradingState::Active,
        valuation,
    }
}

#[test]
fn an_order_notional_limit_without_any_price_refuses() {
    let input = priceless(
        Limits {
            max_order_notional: Some(1_000.0),
            ..Default::default()
        },
        Valuation {
            order_price: None,
            ..active_valuation()
        },
        None,
    );
    assert_eq!(code(require_prices(&input)), "missing_price");
}

#[test]
fn a_position_notional_limit_without_a_position_price_refuses() {
    let input = priceless(
        Limits {
            max_position_notional: Some(1_000.0),
            ..Default::default()
        },
        Valuation {
            position_price: None,
            ..active_valuation()
        },
        Some(100.0),
    );
    assert_eq!(code(require_prices(&input)), "missing_price");
}

#[test]
fn a_price_band_without_a_reference_refuses() {
    let input = priceless(
        Limits {
            price_band_pct: Some(5.0),
            ..Default::default()
        },
        Valuation {
            reference_price: None,
            ..active_valuation()
        },
        Some(100.0),
    );
    assert_eq!(code(require_prices(&input)), "missing_price");
}

#[test]
fn missing_prices_do_not_matter_without_a_limit_that_needs_them() {
    let input = priceless(
        Limits {
            max_order_qty: Some(10.0),
            ..Default::default()
        },
        Valuation {
            order_price: None,
            position_price: None,
            reference_price: None,
        },
        None,
    );
    assert!(require_prices(&input).is_ok());
}

#[test]
fn evaluate_alone_still_skips_a_limit_whose_price_is_missing() {
    let input = priceless(
        Limits {
            max_order_notional: Some(1_000.0),
            ..Default::default()
        },
        Valuation {
            order_price: None,
            ..active_valuation()
        },
        None,
    );
    assert!(
        evaluate(&input).is_ok(),
        "the OMS relies on this for market orders without a mark"
    );
}

fn pos(position: f64, working_buy: f64, working_sell: f64) -> PositionNotional {
    PositionNotional {
        position,
        working_buy,
        working_sell,
    }
}

fn portfolio(
    limits: PortfolioLimits,
    positions: Vec<PositionNotional>,
    candidate: Option<(usize, f64)>,
) -> PortfolioInput {
    PortfolioInput {
        limits,
        positions,
        open_orders: 0,
        candidate,
        candidate_reduces: false,
    }
}

#[test]
fn strictest_of_three_states_wins() {
    use TradingState::*;
    for a in [Active, Reducing, Halted] {
        for b in [Active, Reducing, Halted] {
            let rank = |s: TradingState| match s {
                Active => 0,
                Reducing => 1,
                Halted => 2,
            };
            let want = if rank(a) >= rank(b) { a } else { b };
            assert_eq!(a.strictest(b), want, "{a:?} vs {b:?}");
        }
    }
}

#[test]
fn open_orders_at_the_limit_refuse_one_more() {
    let limits = PortfolioLimits {
        max_open_orders: Some(3),
        ..Default::default()
    };
    let mut input = portfolio(limits, vec![pos(0.0, 0.0, 0.0)], Some((0, 10.0)));
    input.open_orders = 3;
    assert_eq!(code(evaluate_portfolio(&input)), "max_open_orders");
    input.open_orders = 2;
    assert!(evaluate_portfolio(&input).is_ok());
}

#[test]
fn gross_counts_working_orders_on_the_worse_side() {
    let limits = PortfolioLimits {
        max_gross_exposure: Some(140.0),
        ..Default::default()
    };
    let input = portfolio(limits, vec![pos(100.0, 50.0, 0.0)], Some((0, 1.0)));
    assert_eq!(code(evaluate_portfolio(&input)), "max_gross_exposure");
    // With a working sell of 60 the short side is 40: the worse side stays the long 100 + 40.
    let input = portfolio(limits, vec![pos(100.0, 0.0, 60.0)], Some((0, 40.0)));
    assert!(evaluate_portfolio(&input).is_ok());
    // A big working sell flips the worse side to the short one: |100 - 300| = 200.
    let input = portfolio(limits, vec![pos(100.0, 0.0, 300.0)], Some((0, -1.0)));
    assert_eq!(code(evaluate_portfolio(&input)), "max_gross_exposure");
}

#[test]
fn gross_exactly_at_the_limit_passes_one_more_is_refused() {
    let limits = PortfolioLimits {
        max_gross_exposure: Some(110.0),
        ..Default::default()
    };
    let at = portfolio(limits, vec![pos(100.0, 0.0, 0.0)], Some((0, 10.0)));
    assert!(evaluate_portfolio(&at).is_ok());
    let over = portfolio(limits, vec![pos(100.0, 0.0, 0.0)], Some((0, 11.0)));
    assert_eq!(code(evaluate_portfolio(&over)), "max_gross_exposure");
}

#[test]
fn net_uses_position_plus_buys_minus_sells() {
    let limits = PortfolioLimits {
        max_net_exposure: Some(70.0),
        ..Default::default()
    };
    let positions = vec![pos(100.0, 0.0, 0.0), pos(-40.0, 0.0, 0.0)];
    let at = portfolio(limits, positions.clone(), Some((0, 10.0)));
    assert!(evaluate_portfolio(&at).is_ok());
    let over = portfolio(limits, positions, Some((0, 11.0)));
    assert_eq!(code(evaluate_portfolio(&over)), "max_net_exposure");
}

#[test]
fn an_order_that_does_not_raise_exposure_is_never_refused() {
    let limits = PortfolioLimits {
        max_gross_exposure: Some(100.0),
        max_net_exposure: Some(100.0),
        ..Default::default()
    };
    // Long 150, over both limits. A sell of 50 leaves gross at 150 and cuts net to 100.
    let input = portfolio(limits, vec![pos(150.0, 0.0, 0.0)], Some((0, -50.0)));
    assert!(evaluate_portfolio(&input).is_ok());
}

#[test]
fn a_reducing_order_bypasses_the_open_order_cap() {
    let limits = PortfolioLimits {
        max_open_orders: Some(3),
        ..Default::default()
    };
    let mut input = portfolio(limits, vec![pos(100.0, 0.0, 0.0)], Some((0, -100.0)));
    input.open_orders = 3;
    assert_eq!(code(evaluate_portfolio(&input)), "max_open_orders");
    input.candidate_reduces = true;
    assert!(evaluate_portfolio(&input).is_ok());
    input.candidate = Some((0, 10.0));
    input.candidate_reduces = false;
    assert_eq!(code(evaluate_portfolio(&input)), "max_open_orders");
}

#[test]
fn a_flip_at_the_open_order_cap_is_refused() {
    let limits = PortfolioLimits {
        max_open_orders: Some(3),
        ..Default::default()
    };
    let mut input = portfolio(limits, vec![pos(100.0, 0.0, 0.0)], Some((0, -150.0)));
    input.open_orders = 3;
    assert_eq!(code(evaluate_portfolio(&input)), "max_open_orders");
}

#[test]
fn bad_input_is_refused() {
    let limits = PortfolioLimits {
        max_gross_exposure: Some(1e9),
        ..Default::default()
    };
    for bad in [f64::NAN, f64::INFINITY] {
        let input = portfolio(limits, vec![pos(1.0, 0.0, 0.0)], Some((0, bad)));
        assert_eq!(code(evaluate_portfolio(&input)), "invalid_portfolio_input");
        let input = portfolio(limits, vec![pos(bad, 0.0, 0.0)], Some((0, 1.0)));
        assert_eq!(code(evaluate_portfolio(&input)), "invalid_portfolio_input");
        let input = portfolio(limits, vec![pos(1.0, bad, 0.0)], None);
        assert_eq!(code(evaluate_portfolio(&input)), "invalid_portfolio_input");
    }
    let input = portfolio(limits, vec![pos(1.0, 0.0, 0.0)], Some((5, 1.0)));
    assert_eq!(code(evaluate_portfolio(&input)), "invalid_portfolio_input");
}

#[test]
fn daily_loss_breach_is_at_or_below_minus_limit() {
    assert!(daily_loss_breached(-100.0, Some(100.0)));
    assert!(!daily_loss_breached(-99.99, Some(100.0)));
    assert!(!daily_loss_breached(-1e9, None));
    assert!(daily_loss_breached(f64::NAN, Some(100.0)));
}

#[test]
fn empty_limits_always_pass() {
    let mut input = portfolio(
        PortfolioLimits::default(),
        vec![pos(1e12, 1e12, 0.0)],
        Some((0, 1e12)),
    );
    input.open_orders = 1_000_000;
    assert!(evaluate_portfolio(&input).is_ok());
    let flat = portfolio(
        PortfolioLimits::default(),
        vec![pos(0.0, 0.0, 0.0)],
        Some((0, 5.0)),
    );
    assert!(evaluate_portfolio(&flat).is_ok());
}
