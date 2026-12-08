//! Pure rules for synthetic stops: when one fires and how a trailing one
//! moves. No I/O and no clock; the caller passes `now`.

// Unused until the watcher (Task 6) calls it.
#![allow(dead_code)]

use chrono::{DateTime, Duration, Utc};

use crate::domain::orders::state::OrderSide;
use crate::strategies::guard::MAX_MARK_AGE;

/// A mark may be at most this far ahead of `now` (clock skew).
const MAX_MARK_SKEW_SECS: i64 = 5;

pub struct StopSpec {
    pub side: OrderSide,
    pub stop_price: f64,
    pub trail_amount: Option<f64>,
    pub trail_percent: Option<f64>,
    /// Best price seen since arming.
    pub trail_ref: Option<f64>,
    pub armed_at: DateTime<Utc>,
}

pub struct Quote {
    pub bid: f64,
    pub ask: f64,
    pub ts: DateTime<Utc>,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Hold,
    Fire { at: f64 },
    Move { stop_price: f64, trail_ref: f64 },
}

/// A usable mark is two-sided, finite, not crossed, fresh, and not from
/// before the stop was armed. Anything else holds the stop.
fn usable(spec: &StopSpec, q: &Quote, now: DateTime<Utc>) -> bool {
    let sane =
        q.bid.is_finite() && q.ask.is_finite() && q.bid > 0.0 && q.ask > 0.0 && q.ask >= q.bid;
    let max_age = Duration::from_std(MAX_MARK_AGE).unwrap_or(Duration::seconds(30));
    sane && now - q.ts <= max_age
        && q.ts >= spec.armed_at
        && q.ts <= now + Duration::seconds(MAX_MARK_SKEW_SECS)
}

pub fn decide(spec: &StopSpec, quote: Option<&Quote>, now: DateTime<Utc>) -> Decision {
    let Some(q) = quote.filter(|q| usable(spec, q, now)) else {
        return Decision::Hold;
    };
    let sell = matches!(spec.side, OrderSide::Sell);
    // A sell stop watches the bid, a buy stop watches the ask.
    let price = if sell { q.bid } else { q.ask };

    if spec.trail_amount.is_some() || spec.trail_percent.is_some() {
        let best = match spec.trail_ref {
            Some(r) if sell => r.max(price),
            Some(r) => r.min(price),
            None => price,
        };
        if Some(best) != spec.trail_ref {
            let gap = match (spec.trail_amount, spec.trail_percent) {
                (Some(a), _) => a,
                (None, Some(p)) => best * p / 100.0,
                (None, None) => 0.0,
            };
            let derived = if sell { best - gap } else { best + gap };
            // The stop never moves against the position.
            let stop_price = match spec.trail_ref {
                None => derived,
                Some(_) if sell => derived.max(spec.stop_price),
                Some(_) => derived.min(spec.stop_price),
            };
            return Decision::Move {
                stop_price,
                trail_ref: best,
            };
        }
    }

    let hit = if sell {
        price <= spec.stop_price
    } else {
        price >= spec.stop_price
    };
    if hit {
        Decision::Fire { at: price }
    } else {
        Decision::Hold
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        "2026-12-08T12:00:00Z".parse().unwrap()
    }
    fn at(secs: i64) -> DateTime<Utc> {
        t0() + Duration::seconds(secs)
    }
    fn spec(side: OrderSide, stop: f64) -> StopSpec {
        StopSpec {
            side,
            stop_price: stop,
            trail_amount: None,
            trail_percent: None,
            trail_ref: None,
            armed_at: t0(),
        }
    }
    fn q(bid: f64, ask: f64, ts: DateTime<Utc>) -> Quote {
        Quote { bid, ask, ts }
    }
    fn trail(side: OrderSide, stop: f64, r: Option<f64>) -> StopSpec {
        StopSpec {
            trail_amount: Some(5.0),
            trail_ref: r,
            ..spec(side, stop)
        }
    }

    #[test]
    fn decide_holds_on_stale_mark() {
        let s = spec(OrderSide::Sell, 100.0);
        assert_eq!(
            decide(&s, Some(&q(90.0, 91.0, at(10))), at(41)),
            Decision::Hold
        );
        // Exactly 30 s old is still fresh.
        assert_eq!(
            decide(&s, Some(&q(90.0, 91.0, at(10))), at(40)),
            Decision::Fire { at: 90.0 }
        );
        assert_eq!(decide(&s, None, at(10)), Decision::Hold);
    }

    #[test]
    fn decide_holds_on_mark_older_than_arming() {
        let s = StopSpec {
            armed_at: at(10),
            ..spec(OrderSide::Sell, 100.0)
        };
        assert_eq!(
            decide(&s, Some(&q(90.0, 91.0, at(9))), at(12)),
            Decision::Hold
        );
        assert_eq!(
            decide(&s, Some(&q(90.0, 91.0, at(10))), at(12)),
            Decision::Fire { at: 90.0 }
        );
    }

    #[test]
    fn decide_holds_on_one_sided_or_crossed_mark() {
        let s = spec(OrderSide::Sell, 100.0);
        let n = at(5);
        for (b, a) in [
            (0.0, 91.0),
            (90.0, 0.0),
            (-1.0, 91.0),
            (90.0, -1.0),
            (92.0, 91.0),
            (f64::NAN, 91.0),
            (90.0, f64::NAN),
            (f64::INFINITY, f64::INFINITY),
        ] {
            assert_eq!(decide(&s, Some(&q(b, a, n)), n), Decision::Hold, "{b} {a}");
        }
    }

    #[test]
    fn decide_holds_on_future_dated_mark() {
        let s = spec(OrderSide::Sell, 100.0);
        assert_eq!(
            decide(&s, Some(&q(90.0, 91.0, at(16))), at(10)),
            Decision::Hold
        );
        assert_eq!(
            decide(&s, Some(&q(90.0, 91.0, at(15))), at(10)),
            Decision::Fire { at: 90.0 }
        );
    }

    #[test]
    fn sell_fires_at_or_below_stop_on_the_bid() {
        let s = spec(OrderSide::Sell, 100.0);
        let n = at(5);
        assert_eq!(
            decide(&s, Some(&q(100.0, 101.0, n)), n),
            Decision::Fire { at: 100.0 }
        );
        assert_eq!(
            decide(&s, Some(&q(99.0, 101.0, n)), n),
            Decision::Fire { at: 99.0 }
        );
        assert_eq!(decide(&s, Some(&q(100.01, 101.0, n)), n), Decision::Hold);
        // The ask is below the stop but the bid is not.
        assert_eq!(
            decide(&spec(OrderSide::Sell, 102.0), Some(&q(103.0, 104.0, n)), n),
            Decision::Hold
        );
    }

    #[test]
    fn buy_fires_at_or_above_stop_on_the_ask() {
        let s = spec(OrderSide::Buy, 100.0);
        let n = at(5);
        assert_eq!(
            decide(&s, Some(&q(99.0, 100.0, n)), n),
            Decision::Fire { at: 100.0 }
        );
        assert_eq!(
            decide(&s, Some(&q(99.0, 101.0, n)), n),
            Decision::Fire { at: 101.0 }
        );
        assert_eq!(decide(&s, Some(&q(99.0, 99.99, n)), n), Decision::Hold);
    }

    #[test]
    fn trailing_sell_ratchets_up_only() {
        let n = at(5);
        let first = decide(
            &trail(OrderSide::Sell, 0.0, None),
            Some(&q(100.0, 101.0, n)),
            n,
        );
        assert_eq!(
            first,
            Decision::Move {
                stop_price: 95.0,
                trail_ref: 100.0
            }
        );
        let higher = decide(
            &trail(OrderSide::Sell, 95.0, Some(100.0)),
            Some(&q(110.0, 111.0, n)),
            n,
        );
        assert_eq!(
            higher,
            Decision::Move {
                stop_price: 105.0,
                trail_ref: 110.0
            }
        );
    }

    #[test]
    fn trailing_sell_does_not_move_down_on_a_falling_bid() {
        let n = at(5);
        let s = trail(OrderSide::Sell, 105.0, Some(110.0));
        assert_eq!(decide(&s, Some(&q(108.0, 109.0, n)), n), Decision::Hold);
        assert_eq!(
            decide(&s, Some(&q(105.0, 106.0, n)), n),
            Decision::Fire { at: 105.0 }
        );
    }

    #[test]
    fn trailing_buy_ratchets_down_only() {
        let n = at(5);
        let first = decide(
            &trail(OrderSide::Buy, 0.0, None),
            Some(&q(99.0, 100.0, n)),
            n,
        );
        assert_eq!(
            first,
            Decision::Move {
                stop_price: 105.0,
                trail_ref: 100.0
            }
        );
        let lower = decide(
            &trail(OrderSide::Buy, 105.0, Some(100.0)),
            Some(&q(89.0, 90.0, n)),
            n,
        );
        assert_eq!(
            lower,
            Decision::Move {
                stop_price: 95.0,
                trail_ref: 90.0
            }
        );
        let rising = trail(OrderSide::Buy, 95.0, Some(90.0));
        assert_eq!(decide(&rising, Some(&q(92.0, 93.0, n)), n), Decision::Hold);
        assert_eq!(
            decide(&rising, Some(&q(94.0, 95.0, n)), n),
            Decision::Fire { at: 95.0 }
        );
    }

    #[test]
    fn trailing_percent_matches_amount_math() {
        let n = at(5);
        let pct = StopSpec {
            trail_amount: None,
            trail_percent: Some(5.0),
            ..trail(OrderSide::Sell, 0.0, None)
        };
        let amt = StopSpec {
            trail_amount: Some(5.0),
            ..trail(OrderSide::Sell, 0.0, None)
        };
        // 5% of 100 is 5.
        assert_eq!(
            decide(&pct, Some(&q(100.0, 101.0, n)), n),
            decide(&amt, Some(&q(100.0, 101.0, n)), n)
        );
        let buy = StopSpec {
            trail_amount: None,
            trail_percent: Some(10.0),
            ..trail(OrderSide::Buy, 0.0, None)
        };
        assert_eq!(
            decide(&buy, Some(&q(99.0, 100.0, n)), n),
            Decision::Move {
                stop_price: 110.0,
                trail_ref: 100.0
            }
        );
    }

    #[test]
    fn trailing_moves_before_it_fires() {
        // The bid is above the old reference, and the old stop is above the
        // new bid by nothing: the pass ratchets and does not fire.
        let n = at(5);
        let s = trail(OrderSide::Sell, 95.0, Some(100.0));
        assert_eq!(
            decide(&s, Some(&q(101.0, 102.0, n)), n),
            Decision::Move {
                stop_price: 96.0,
                trail_ref: 101.0
            }
        );
        // A stop that is already crossed does not fire on a ratchet pass either.
        let crossed = trail(OrderSide::Sell, 120.0, Some(100.0));
        assert!(matches!(
            decide(&crossed, Some(&q(101.0, 102.0, n)), n),
            Decision::Move { .. }
        ));
    }
}
