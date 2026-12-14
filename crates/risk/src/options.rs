//! Black-Scholes with a continuous dividend yield: price, greeks and implied
//! volatility of a European option. US equity options are American, so callers
//! label it "model". The cockpit runs the same model in TypeScript
//! (`clients/web/src/optionModel.ts`); both are tested on the same values.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionKind {
    Call,
    Put,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelInput {
    pub kind: OptionKind,
    pub spot: f64,
    pub strike: f64,
    /// Time to expiry in years (calendar days / 365).
    pub years: f64,
    /// Annual volatility, 0.2 = 20 %.
    pub vol: f64,
    /// Continuous risk-free rate, 0.04 = 4 %.
    pub rate: f64,
    /// Continuous dividend yield.
    pub div: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Greeks {
    pub delta: f64,
    pub gamma: f64,
    /// Per calendar day.
    pub theta: f64,
    /// Per volatility point (1 %).
    pub vega: f64,
}

/// erfc by the Chebyshev fit of Numerical Recipes (error below 1.2e-7).
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let r = t * (-z * z - 1.26551223
        + t * (1.00002368
            + t * (0.37409196
                + t * (0.09678418
                    + t * (-0.18628806 + t * (0.27886807 + t * (-1.13520398 + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277)))))))))
        .exp();
    if x >= 0.0 {
        r
    } else {
        2.0 - r
    }
}

pub fn norm_cdf(x: f64) -> f64 {
    0.5 * erfc(-x / std::f64::consts::SQRT_2)
}

pub fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / (2.0 * std::f64::consts::PI).sqrt()
}

fn intrinsic(i: &ModelInput) -> f64 {
    match i.kind {
        OptionKind::Call => (i.spot - i.strike).max(0.0),
        OptionKind::Put => (i.strike - i.spot).max(0.0),
    }
}

fn d1d2(i: &ModelInput) -> (f64, f64) {
    let sd = i.vol * i.years.sqrt();
    let d1 = ((i.spot / i.strike).ln() + (i.rate - i.div + 0.5 * i.vol * i.vol) * i.years) / sd;
    (d1, d1 - sd)
}

/// The option's model price. At or after expiry, or with no volatility, its intrinsic value.
pub fn price(i: &ModelInput) -> f64 {
    if i.years <= 0.0 || i.vol <= 0.0 {
        return intrinsic(i);
    }
    let (d1, d2) = d1d2(i);
    let fwd_s = i.spot * (-i.div * i.years).exp();
    let pv_k = i.strike * (-i.rate * i.years).exp();
    match i.kind {
        OptionKind::Call => fwd_s * norm_cdf(d1) - pv_k * norm_cdf(d2),
        OptionKind::Put => pv_k * norm_cdf(-d2) - fwd_s * norm_cdf(-d1),
    }
}

/// Delta, gamma, theta per day and vega per volatility point. At expiry only delta is left.
pub fn greeks(i: &ModelInput) -> Greeks {
    if i.years <= 0.0 || i.vol <= 0.0 {
        let delta = match i.kind {
            OptionKind::Call if i.spot > i.strike => 1.0,
            OptionKind::Put if i.spot < i.strike => -1.0,
            _ => 0.0,
        };
        return Greeks { delta, gamma: 0.0, theta: 0.0, vega: 0.0 };
    }
    let (d1, d2) = d1d2(i);
    let qd = (-i.div * i.years).exp();
    let rd = (-i.rate * i.years).exp();
    let sqrt_t = i.years.sqrt();
    let pdf = norm_pdf(d1);
    let gamma = qd * pdf / (i.spot * i.vol * sqrt_t);
    let vega = i.spot * qd * pdf * sqrt_t / 100.0;
    let decay = -(i.spot * qd * pdf * i.vol) / (2.0 * sqrt_t);
    let (delta, theta) = match i.kind {
        OptionKind::Call => (
            qd * norm_cdf(d1),
            decay - i.rate * i.strike * rd * norm_cdf(d2) + i.div * i.spot * qd * norm_cdf(d1),
        ),
        OptionKind::Put => (
            -qd * norm_cdf(-d1),
            decay + i.rate * i.strike * rd * norm_cdf(-d2) - i.div * i.spot * qd * norm_cdf(-d1),
        ),
    };
    Greeks { delta, gamma, theta: theta / 365.0, vega }
}

const VOL_MIN: f64 = 1e-4;
const VOL_MAX: f64 = 5.0;

/// The volatility at which the model gives `target` (`i.vol` is ignored), or `None`
/// when no volatility does: a price at or below the discounted intrinsic value, or above the bound.
pub fn implied_vol(i: &ModelInput, target: f64) -> Option<f64> {
    if !(target > 0.0) || i.years <= 0.0 || !(i.spot > 0.0) || !(i.strike > 0.0) {
        return None;
    }
    let at = |vol: f64| price(&ModelInput { vol, ..*i });
    let (mut lo, mut hi) = (VOL_MIN, VOL_MAX);
    if target <= at(lo) || target >= at(hi) {
        return None;
    }
    // Newton from 30 %, falling back to bisection whenever a step leaves the bracket.
    let mut vol = 0.3;
    for _ in 0..100 {
        let diff = at(vol) - target;
        if diff.abs() < 1e-8 {
            return Some(vol);
        }
        if diff > 0.0 {
            hi = vol;
        } else {
            lo = vol;
        }
        let v = greeks(&ModelInput { vol, ..*i }).vega * 100.0;
        let next = if v > 1e-12 { vol - diff / v } else { f64::NAN };
        vol = if next > lo && next < hi { next } else { (lo + hi) / 2.0 };
    }
    Some(vol)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(actual: f64, expected: f64, tol: f64) {
        assert!((actual - expected).abs() <= tol, "{actual} is not within {tol} of {expected}");
    }

    // Haug: S = K = 100, T = 1, r = 5 %, σ = 20 %.
    const ATM: ModelInput = ModelInput { kind: OptionKind::Call, spot: 100.0, strike: 100.0, years: 1.0, vol: 0.2, rate: 0.05, div: 0.0 };

    #[test]
    fn prices_match_the_textbook() {
        near(price(&ATM), 10.4506, 1e-4);
        near(price(&ModelInput { kind: OptionKind::Put, ..ATM }), 5.5735, 1e-4);
        let hull = ModelInput { kind: OptionKind::Call, spot: 42.0, strike: 40.0, years: 0.5, vol: 0.2, rate: 0.1, div: 0.0 };
        near(price(&hull), 4.76, 0.005);
        near(price(&ModelInput { kind: OptionKind::Put, ..hull }), 0.81, 0.005);
        let index = ModelInput { kind: OptionKind::Call, spot: 930.0, strike: 900.0, years: 2.0 / 12.0, vol: 0.2, rate: 0.08, div: 0.03 };
        near(price(&index), 51.83, 0.01);
    }

    #[test]
    fn greeks_match_the_textbook_theta_per_day_vega_per_point() {
        let call = greeks(&ATM);
        near(call.delta, 0.636831, 1e-5);
        near(call.gamma, 0.018762, 1e-5);
        near(call.vega, 0.375240, 1e-5);
        near(call.theta, -6.414 / 365.0, 1e-5);
        let put = greeks(&ModelInput { kind: OptionKind::Put, ..ATM });
        near(put.delta, 0.636831 - 1.0, 1e-5);
        near(put.theta, -1.658 / 365.0, 1e-5);
    }

    #[test]
    fn put_call_parity_holds_with_a_dividend_yield() {
        for strike in [80.0, 100.0, 125.0] {
            let c = ModelInput { strike, div: 0.02, ..ATM };
            let parity = c.spot * (-c.div * c.years).exp() - strike * (-c.rate * c.years).exp();
            near(price(&c) - price(&ModelInput { kind: OptionKind::Put, ..c }), parity, 1e-6);
        }
    }

    #[test]
    fn implied_vol_round_trips_and_refuses_impossible_prices() {
        for vol in [0.05, 0.2, 0.75, 2.0] {
            for kind in [OptionKind::Call, OptionKind::Put] {
                let i = ModelInput { kind, strike: 110.0, vol, ..ATM };
                near(implied_vol(&i, price(&i)).unwrap(), vol, 1e-6);
            }
        }
        assert_eq!(implied_vol(&ATM, 0.0), None);
        assert_eq!(implied_vol(&ModelInput { strike: 50.0, ..ATM }, 40.0), None);
        assert_eq!(implied_vol(&ModelInput { years: 0.0, ..ATM }, 5.0), None);
    }

    #[test]
    fn at_expiry_an_option_is_its_intrinsic_value() {
        assert_eq!(price(&ModelInput { spot: 110.0, years: 0.0, ..ATM }), 10.0);
        let put = greeks(&ModelInput { kind: OptionKind::Put, spot: 90.0, years: 0.0, ..ATM });
        assert_eq!((put.delta, put.gamma), (-1.0, 0.0));
    }
}
