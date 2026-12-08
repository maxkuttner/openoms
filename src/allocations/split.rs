//! Pure split rules for block orders. No I/O. Quantities use integer units of 1e-8.
//! Inputs above `MAX_ABS` (1e12) or not finite fail. The split itself is exact
//! in integer units. But the result is `f64`, and `f64` holds a unit count
//! exactly only up to 2^53 (about 9e7 in quantity). Above that, the parts can
//! differ from the total by float rounding. A product of two unit counts can
//! overflow i128; checked maths turns that into an error.

use std::collections::HashSet;
use std::fmt;
use uuid::Uuid;

pub const UNIT: f64 = 1e-8;

/// Units in one whole quantity (the exact inverse of `UNIT`).
const SCALE: f64 = 1e8;

/// The largest quantity, weight or fee that the split accepts.
pub const MAX_ABS: f64 = 1e12;

/// Convert a quantity to integer units (nearest 1e-8).
pub fn to_units(q: f64) -> i128 {
    (q * SCALE).round() as i128
}

/// Convert integer units back to a quantity.
pub fn from_units(u: i128) -> f64 {
    u as f64 / SCALE
}

/// A finite number with an absolute value up to `MAX_ABS`.
pub(crate) fn in_range(x: f64) -> bool {
    x.is_finite() && x.abs() <= MAX_ABS
}

#[derive(Debug, Clone)]
pub struct Leg {
    pub portfolio_id: Uuid,
    pub weight: f64,
    pub residual: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Fixed,
    Percent,
    Weight,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Fixed => "fixed",
            Mode::Percent => "percent",
            Mode::Weight => "weight",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "fixed" => Some(Mode::Fixed),
            "percent" => Some(Mode::Percent),
            "weight" => Some(Mode::Weight),
            _ => None,
        }
    }
}

/// Index of the leg that takes the rest: the marked leg, else the first.
pub(crate) fn residual_index(legs: &[Leg]) -> usize {
    legs.iter().position(|l| l.residual).unwrap_or(0)
}

/// Share `count` items by integer weights. Each gets floor(count * w / sum).
/// Left-over items go one each to the largest remainders; a tie goes to the earlier index.
/// If all weights are zero, the whole count goes to `fallback`.
/// It returns an error if a sum or product does not fit in i128.
fn largest_remainder(count: i128, weights: &[i128], fallback: usize) -> Result<Vec<i128>, PlanError> {
    let mut out = vec![0i128; weights.len()];
    if weights.is_empty() || count <= 0 {
        return Ok(out);
    }
    let mut sum: i128 = 0;
    for &w in weights {
        sum = sum.checked_add(w).ok_or(PlanError::OutOfRange)?;
    }
    if sum <= 0 {
        out[fallback] = count;
        return Ok(out);
    }
    let mut rems: Vec<(i128, usize)> = Vec::with_capacity(weights.len());
    for (i, &w) in weights.iter().enumerate() {
        let p = count.checked_mul(w).ok_or(PlanError::OutOfRange)?;
        out[i] = p / sum;
        rems.push((p % sum, i));
    }
    let left = count - out.iter().sum::<i128>();
    // Largest remainder first; equal remainders keep leg order.
    rems.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for &(_, i) in rems.iter().take(left as usize) {
        out[i] += 1;
    }
    Ok(out)
}

/// Split a filled quantity over the legs. The sum equals `total` exactly, in units.
/// A lot size below 1e-8 counts as one unit. A negative total is an error.
pub fn split_qty(total: f64, lot: Option<f64>, legs: &[Leg]) -> Result<Vec<f64>, PlanError> {
    if !in_range(total) || total < 0.0 || !lot.map_or(true, |l| in_range(l) && l >= 0.0) {
        return Err(PlanError::OutOfRange);
    }
    if legs.iter().any(|l| !in_range(l.weight) || l.weight < 0.0) {
        return Err(PlanError::OutOfRange);
    }
    if legs.is_empty() {
        return Ok(Vec::new());
    }
    let total_u = to_units(total);
    let lot_u = lot.map(to_units).filter(|&l| l > 0).unwrap_or(1);
    let weights: Vec<i128> = legs.iter().map(|l| to_units(l.weight)).collect();
    let res = residual_index(legs);

    let lots = largest_remainder(total_u / lot_u, &weights, res)?;
    let mut parts: Vec<i128> = lots.iter().map(|n| n * lot_u).collect();
    parts[res] += total_u % lot_u;
    Ok(parts.into_iter().map(from_units).collect())
}

/// Split a fee over the legs, weighted by their quantities. The rest goes to `residual`.
/// The sum equals `total` exactly, in units. If all quantities are zero, the
/// whole fee goes to `residual`.
pub fn split_fee(total: f64, qtys: &[f64], residual: usize) -> Result<Vec<f64>, PlanError> {
    if !in_range(total) || qtys.iter().any(|&q| !in_range(q) || q < 0.0) {
        return Err(PlanError::OutOfRange);
    }
    if qtys.is_empty() {
        return Ok(Vec::new());
    }
    let residual = residual.min(qtys.len() - 1);
    let weights: Vec<i128> = qtys.iter().map(|&q| to_units(q)).collect();
    let total_u = to_units(total);
    // A negative fee (rebate) is split as a positive and negated.
    let parts = largest_remainder(total_u.abs(), &weights, residual)?;
    let sign = if total_u < 0 { -1 } else { 1 };
    Ok(parts.into_iter().map(|p| from_units(sign * p)).collect())
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlanError {
    NoLegs,
    DuplicatePortfolio,
    NonPositiveWeight,
    WrongSum { want: f64, got: f64 },
    ManyResiduals,
    OutOfRange,
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::NoLegs => write!(f, "the plan has no legs"),
            PlanError::DuplicatePortfolio => write!(f, "a portfolio is in the plan more than once"),
            PlanError::NonPositiveWeight => write!(f, "every weight must be a number above zero"),
            PlanError::WrongSum { want, got } => {
                write!(f, "the weights must add up to {want}, but they add up to {got}")
            }
            PlanError::ManyResiduals => write!(f, "only one leg can take the rest"),
            PlanError::OutOfRange => write!(f, "a number is not finite or is above 1e12"),
        }
    }
}

impl std::error::Error for PlanError {}

/// Check a plan. It fails closed: any doubt is an error.
pub fn validate_plan(mode: Mode, order_qty: f64, legs: &[Leg]) -> Result<(), PlanError> {
    if legs.is_empty() {
        return Err(PlanError::NoLegs);
    }
    if !in_range(order_qty) || legs.iter().any(|l| !in_range(l.weight)) {
        return Err(PlanError::OutOfRange);
    }
    if legs.iter().any(|l| to_units(l.weight) <= 0) {
        return Err(PlanError::NonPositiveWeight);
    }
    let mut seen = HashSet::new();
    if !legs.iter().all(|l| seen.insert(l.portfolio_id)) {
        return Err(PlanError::DuplicatePortfolio);
    }
    if legs.iter().filter(|l| l.residual).count() > 1 {
        return Err(PlanError::ManyResiduals);
    }
    let want = match mode {
        Mode::Fixed => order_qty,
        Mode::Percent => 100.0,
        Mode::Weight => return Ok(()),
    };
    let got_u: i128 = legs.iter().map(|l| to_units(l.weight)).sum();
    // Percent weights are rounded decimals: allow 1e-6 per leg. A fixed plan must match to 1 unit.
    let tol = match mode {
        Mode::Percent => 100 * legs.len() as i128,
        _ => 1,
    };
    if (got_u - to_units(want)).abs() > tol {
        return Err(PlanError::WrongSum { want, got: from_units(got_u) });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    fn leg(w: f64) -> Leg {
        Leg { portfolio_id: Uuid::new_v4(), weight: w, residual: false }
    }

    fn legs(ws: &[f64]) -> Vec<Leg> {
        ws.iter().map(|&w| leg(w)).collect()
    }

    fn units(v: &[f64]) -> Vec<i128> {
        v.iter().map(|&q| to_units(q)).collect()
    }

    #[test]
    fn split_qty_sums_to_total_for_random_inputs() {
        let mut rng = StdRng::seed_from_u64(32);
        for _ in 0..500 {
            let total_u: i128 = rng.gen_range(0..10_000_000_000_000i64) as i128;
            let total = from_units(total_u);
            let lot = if rng.gen_bool(0.7) {
                Some(from_units(rng.gen_range(1..5_000_000_000i64) as i128))
            } else {
                None
            };
            let n = rng.gen_range(1..=7);
            let mut ls: Vec<Leg> = (0..n)
                .map(|_| leg(from_units(rng.gen_range(1..1_000_000_000_000i64) as i128)))
                .collect();
            if rng.gen_bool(0.5) {
                let k = rng.gen_range(0..n);
                ls[k].residual = true;
            }
            let parts = split_qty(total, lot, &ls).unwrap();
            assert_eq!(parts.len(), n);
            assert!(parts.iter().all(|&p| p >= 0.0));
            assert_eq!(units(&parts).iter().sum::<i128>(), to_units(total));
        }
    }

    #[test]
    fn largest_remainder_gives_the_extra_lot_to_the_biggest_fraction() {
        let p = split_qty(10.0, Some(1.0), &legs(&[1.0, 1.0, 1.0])).unwrap();
        assert_eq!(units(&p), units(&[4.0, 3.0, 3.0]));
        let p = split_qty(7.0, Some(1.0), &legs(&[5.0, 3.0, 2.0])).unwrap();
        assert_eq!(units(&p), units(&[4.0, 2.0, 1.0]));
    }

    #[test]
    fn lot_step_keeps_every_part_a_lot_multiple_except_the_residual() {
        let mut ls = legs(&[1.0, 1.0, 1.0]);
        ls[2].residual = true;
        let p = split_qty(1005.0, Some(10.0), &ls).unwrap();
        assert_eq!(units(&p).iter().sum::<i128>(), to_units(1005.0));
        assert_eq!(p[0] % 10.0, 0.0);
        assert_eq!(p[1] % 10.0, 0.0);
        assert_eq!(p[2] % 10.0, 5.0);
    }

    #[test]
    fn sub_lot_rest_goes_to_the_residual_leg() {
        let mut ls = legs(&[1.0, 1.0, 1.0]);
        ls[1].residual = true;
        let p = split_qty(5.0, Some(10.0), &ls).unwrap();
        assert_eq!(units(&p), units(&[0.0, 5.0, 0.0]));
        // No marked leg: the first leg takes it.
        let p = split_qty(5.0, Some(10.0), &legs(&[1.0, 1.0])).unwrap();
        assert_eq!(units(&p), units(&[5.0, 0.0]));
    }

    #[test]
    fn a_leg_may_get_zero() {
        let p = split_qty(1.0, Some(1.0), &legs(&[1.0, 1.0, 1.0])).unwrap();
        assert_eq!(units(&p), units(&[1.0, 0.0, 0.0]));
    }

    #[test]
    fn fixed_plan_full_fill_gives_the_fixed_quantities() {
        let p = split_qty(100.0, None, &legs(&[30.0, 70.0])).unwrap();
        assert_eq!(units(&p), units(&[30.0, 70.0]));
    }

    #[test]
    fn fixed_plan_part_fill_uses_the_weights() {
        let p = split_qty(50.0, None, &legs(&[30.0, 70.0])).unwrap();
        assert_eq!(units(&p), units(&[15.0, 35.0]));
    }

    #[test]
    fn split_fee_sums_to_total_and_follows_quantity() {
        let f = split_fee(1.00000001, &[3.0, 3.0, 4.0], 2).unwrap();
        assert_eq!(units(&f).iter().sum::<i128>(), to_units(1.00000001));
        assert_eq!(units(&f), vec![30_000_000, 30_000_000, 40_000_001]);
        // A negative fee (rebate) also sums exactly.
        let f = split_fee(-0.00000005, &[1.0, 2.0], 0).unwrap();
        assert_eq!(units(&f).iter().sum::<i128>(), -5);
    }

    #[test]
    fn validate_plan_rules() {
        let ok = legs(&[30.0, 70.0]);
        assert_eq!(validate_plan(Mode::Fixed, 100.0, &ok), Ok(()));
        assert_eq!(validate_plan(Mode::Percent, 5.0, &ok), Ok(()));
        assert_eq!(validate_plan(Mode::Weight, 5.0, &legs(&[1.0, 9.0])), Ok(()));

        assert_eq!(validate_plan(Mode::Weight, 1.0, &[]), Err(PlanError::NoLegs));

        let mut dup = legs(&[1.0, 1.0]);
        dup[1].portfolio_id = dup[0].portfolio_id;
        assert_eq!(validate_plan(Mode::Weight, 1.0, &dup), Err(PlanError::DuplicatePortfolio));

        for w in [0.0, -1.0, 1e-9] {
            assert_eq!(
                validate_plan(Mode::Weight, 1.0, &legs(&[1.0, w])),
                Err(PlanError::NonPositiveWeight)
            );
        }
        for w in [f64::NAN, f64::INFINITY, 1e13] {
            assert_eq!(
                validate_plan(Mode::Weight, 1.0, &legs(&[1.0, w])),
                Err(PlanError::OutOfRange)
            );
        }

        let mut two = legs(&[1.0, 1.0]);
        two[0].residual = true;
        two[1].residual = true;
        assert_eq!(validate_plan(Mode::Weight, 1.0, &two), Err(PlanError::ManyResiduals));

        assert_eq!(
            validate_plan(Mode::Fixed, 90.0, &ok),
            Err(PlanError::WrongSum { want: 90.0, got: 100.0 })
        );
        assert!(matches!(
            validate_plan(Mode::Percent, 100.0, &legs(&[30.0, 60.0])),
            Err(PlanError::WrongSum { .. })
        ));
        assert!(!PlanError::NoLegs.to_string().is_empty());
    }

    #[test]
    fn mode_names_round_trip() {
        for m in [Mode::Fixed, Mode::Percent, Mode::Weight] {
            assert_eq!(Mode::parse(m.as_str()), Some(m));
        }
        assert_eq!(Mode::parse("x"), None);
    }

    #[test]
    fn huge_and_non_finite_inputs_fail_closed() {
        let ls = legs(&[1.0, 2.0]);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e13, -1.0] {
            assert_eq!(split_qty(bad, None, &ls), Err(PlanError::OutOfRange));
            assert_eq!(split_qty(1.0, Some(bad), &ls), Err(PlanError::OutOfRange));
            assert!(split_qty(1.0, None, &legs(&[1.0, bad])).is_err());
            assert!(split_fee(1.0, &[1.0, bad], 0).is_err());
        }
        assert_eq!(split_fee(f64::NAN, &[1.0], 0), Err(PlanError::OutOfRange));
        assert_eq!(split_fee(1e13, &[1.0], 0), Err(PlanError::OutOfRange));
        assert_eq!(validate_plan(Mode::Fixed, f64::NAN, &ls), Err(PlanError::OutOfRange));
        // The largest total with the largest weights overflows i128: an error, no wrap.
        assert_eq!(
            split_qty(1e12, None, &legs(&[1e12, 1e12, 1e12])),
            Err(PlanError::OutOfRange)
        );
        // A large total with normal weights works (exact below 2^53 units).
        let p = split_qty(5e7, None, &legs(&[1.0, 2.0, 3.0])).unwrap();
        assert_eq!(units(&p).iter().sum::<i128>(), to_units(5e7));
        assert!(split_qty(1e12, None, &legs(&[1.0, 2.0, 3.0])).is_ok());
    }

    #[test]
    fn small_lots_and_float_noise_stay_exact() {
        let ls = legs(&[1.0, 1.0, 1.0]);
        for lot in [0.001, 1e-8, 1e-9] {
            let p = split_qty(1.234, Some(lot), &ls).unwrap();
            assert_eq!(units(&p).iter().sum::<i128>(), to_units(1.234));
        }
        let p = split_qty(0.30000000000000004, None, &legs(&[1.0, 2.0])).unwrap();
        assert_eq!(units(&p).iter().sum::<i128>(), 30_000_000);
        assert_eq!(from_units(to_units(0.1)), 0.1);
    }

    #[test]
    fn split_fee_with_zero_quantities_goes_to_the_residual() {
        let f = split_fee(0.5, &[0.0, 0.0, 0.0], 1).unwrap();
        assert_eq!(units(&f), vec![0, 50_000_000, 0]);
    }

    #[test]
    fn seven_leg_percent_plan_passes() {
        let ls = legs(&[100.0 / 7.0; 7]);
        assert_eq!(validate_plan(Mode::Percent, 1.0, &ls), Ok(()));
        let ls = legs(&[14.0; 7]);
        assert!(matches!(validate_plan(Mode::Percent, 1.0, &ls), Err(PlanError::WrongSum { .. })));
    }
}
