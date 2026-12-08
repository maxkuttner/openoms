//! Slippage of one order and the weighted mean of many. No I/O.

use std::collections::BTreeMap;

use crate::algos::schedule::slippage_bps;
use crate::domain::orders::state::OrderSide;

/// A VWAP needs this share of the window minutes with a stored volume.
pub const VWAP_MIN_COVERAGE_PCT: i64 = 80;

const NO_ARRIVAL: &str = "no arrival price recorded";
const BAD_PRICE: &str = "no valid price";

#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    pub slippage_arrival_bps: Option<f64>,
    pub slippage_vwap_bps: Option<f64>,
    pub arrival_reason: Option<String>,
    pub vwap_reason: Option<String>,
}

/// Slippage against the arrival price and the VWAP. Positive is a cost.
/// A number that cannot be computed is `None` with a reason.
pub fn measure(side: OrderSide, avg_px: f64, arrival_px: Option<f64>, vwap: Result<f64, String>) -> Measure {
    let (slippage_arrival_bps, arrival_reason) = match arrival_px {
        None => (None, Some(NO_ARRIVAL.to_string())),
        Some(a) => match slippage_bps(side, avg_px, a) {
            Some(b) => (Some(b), None),
            None => (None, Some(BAD_PRICE.to_string())),
        },
    };
    let (slippage_vwap_bps, vwap_reason) = match vwap {
        Err(reason) => (None, Some(reason)),
        Ok(v) => match slippage_bps(side, avg_px, v) {
            Some(b) => (Some(b), None),
            None => (None, Some(BAD_PRICE.to_string())),
        },
    };
    Measure { slippage_arrival_bps, slippage_vwap_bps, arrival_reason, vwap_reason }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[schema(as = TcaRow)]
pub struct Row {
    /// `None` for a portfolio without a strategy
    pub group: Option<String>,
    pub currency: String,
    pub orders: i64,
    pub measured_arrival: i64,
    pub measured_vwap: i64,
    pub arrival_bps: Option<f64>,
    pub vwap_bps: Option<f64>,
}

/// Sum of bps x notional, sum of notional and the count, for one benchmark.
#[derive(Default)]
struct Acc {
    weighted: f64,
    notional: f64,
    count: i64,
}

impl Acc {
    /// An order counts only with a finite number and a positive finite notional.
    fn add(&mut self, bps: Option<f64>, notional: f64) {
        let Some(b) = bps.filter(|b| b.is_finite()) else { return };
        if !notional.is_finite() || notional <= 0.0 {
            return;
        }
        self.weighted += b * notional;
        self.notional += notional;
        self.count += 1;
    }

    fn mean(&self) -> Option<f64> {
        (self.count > 0).then(|| self.weighted / self.notional).filter(|m| m.is_finite())
    }
}

#[derive(Default)]
struct Group {
    orders: i64,
    arrival: Acc,
    vwap: Acc,
}

/// Mean slippage per (group, currency), weighted by notional. Currencies stay apart.
/// Input per order: (group, currency, notional, arrival bps, vwap bps).
pub fn aggregate(rows: &[(Option<String>, String, f64, Option<f64>, Option<f64>)]) -> Vec<Row> {
    let mut map: BTreeMap<(Option<&str>, &str), Group> = BTreeMap::new();
    for (group, currency, notional, arrival, vwap) in rows {
        let g = map.entry((group.as_deref(), currency)).or_default();
        g.orders += 1;
        g.arrival.add(*arrival, *notional);
        g.vwap.add(*vwap, *notional);
    }
    map.into_iter()
        .map(|((group, currency), g)| Row {
            group: group.map(String::from),
            currency: currency.to_string(),
            orders: g.orders,
            measured_arrival: g.arrival.count,
            measured_vwap: g.vwap.count,
            arrival_bps: g.arrival.mean(),
            vwap_bps: g.vwap.mean(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(g: &str, c: &str, n: f64, a: Option<f64>, v: Option<f64>) -> (Option<String>, String, f64, Option<f64>, Option<f64>) {
        (Some(g.into()), c.into(), n, a, v)
    }

    #[test]
    fn slippage_sign_for_buy_and_sell() {
        let m = |side, px| measure(side, px, Some(100.0), Ok(100.0)).slippage_arrival_bps.unwrap();
        assert!((m(OrderSide::Buy, 101.0) - 100.0).abs() < 1e-9);
        assert!((m(OrderSide::Sell, 99.0) - 100.0).abs() < 1e-9);
        assert!((m(OrderSide::Sell, 101.0) + 100.0).abs() < 1e-9);
        let v = measure(OrderSide::Sell, 99.0, None, Ok(100.0));
        assert!((v.slippage_vwap_bps.unwrap() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn no_arrival_price_gives_a_reason_not_a_number() {
        let m = measure(OrderSide::Buy, 100.0, None, Ok(100.0));
        assert_eq!(m.slippage_arrival_bps, None);
        assert_eq!(m.arrival_reason.as_deref(), Some("no arrival price recorded"));
        assert_eq!(m.vwap_reason, None);
    }

    #[test]
    fn a_bad_vwap_gives_its_reason_and_keeps_the_arrival_number() {
        let m = measure(OrderSide::Buy, 101.0, Some(100.0), Err("not enough volume data".into()));
        assert!(m.slippage_arrival_bps.is_some());
        assert_eq!(m.slippage_vwap_bps, None);
        assert_eq!(m.vwap_reason.as_deref(), Some("not enough volume data"));
    }

    #[test]
    fn non_finite_input_gives_a_reason_not_a_number() {
        let m = measure(OrderSide::Buy, f64::NAN, Some(f64::INFINITY), Ok(f64::NAN));
        assert_eq!(m.slippage_arrival_bps, None);
        assert_eq!(m.slippage_vwap_bps, None);
        assert!(m.arrival_reason.is_some() && m.vwap_reason.is_some());
        let z = measure(OrderSide::Buy, 100.0, Some(0.0), Ok(0.0));
        assert!(z.slippage_arrival_bps.is_none() && z.slippage_vwap_bps.is_none());
    }

    #[test]
    fn aggregate_weights_by_notional() {
        let r = aggregate(&[row("A", "USD", 100_000.0, Some(10.0), Some(1.0)), row("A", "USD", 300_000.0, Some(40.0), Some(1.0))]);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].arrival_bps, Some(32.5));
        assert_eq!(r[0].vwap_bps, Some(1.0));
    }

    #[test]
    fn aggregate_skips_orders_without_a_number_but_counts_them() {
        let r = aggregate(&[
            row("A", "USD", 100.0, Some(10.0), None),
            row("A", "USD", 100.0, Some(20.0), None),
            row("A", "USD", 100.0, None, None),
        ]);
        assert_eq!(r[0].orders, 3);
        assert_eq!(r[0].measured_arrival, 2);
        assert_eq!(r[0].measured_vwap, 0);
        assert_eq!(r[0].arrival_bps, Some(15.0));
    }

    #[test]
    fn aggregate_all_unmeasured_is_none_not_zero() {
        let r = aggregate(&[row("A", "USD", 100.0, None, None)]);
        assert_eq!((r[0].arrival_bps, r[0].vwap_bps), (None, None));
    }

    #[test]
    fn aggregate_keeps_currencies_apart() {
        let r = aggregate(&[row("A", "USD", 100.0, Some(10.0), None), row("A", "EUR", 100.0, Some(30.0), None), row("0", "USD", 1.0, None, None)]);
        let keys: Vec<_> = r.iter().map(|x| (x.group.as_deref().unwrap(), x.currency.as_str())).collect();
        assert_eq!(keys, vec![("0", "USD"), ("A", "EUR"), ("A", "USD")]);
        assert_eq!(r[1].arrival_bps, Some(30.0));
        assert_eq!(r[2].arrival_bps, Some(10.0));
    }

    #[test]
    fn aggregate_fails_closed_on_bad_numbers() {
        let r = aggregate(&[
            row("A", "USD", f64::NAN, Some(10.0), Some(f64::NAN)),
            row("A", "USD", 0.0, Some(10.0), None),
            row("A", "USD", -5.0, Some(10.0), None),
            row("A", "USD", 100.0, Some(f64::INFINITY), None),
            row("A", "USD", 100.0, Some(7.0), None),
        ]);
        assert_eq!(r[0].orders, 5);
        assert_eq!(r[0].measured_arrival, 1);
        assert_eq!(r[0].arrival_bps, Some(7.0));
        assert_eq!(r[0].vwap_bps, None);
    }
}
