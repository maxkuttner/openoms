//! Pure schedule maths for TWAP, VWAP and POV. No I/O. The clock and the data are arguments.
//! Quantities use the integer units of `allocations::split` (1e-8). A bad input
//! (not finite, out of range) gives 0 or an error: the algo sends nothing.

use crate::allocations::split::{from_units, in_range, to_units, MAX_ABS};
use crate::domain::orders::state::OrderSide;
use chrono::{DateTime, Utc};

pub const MIN_SLICE_SECS: i64 = 10;
pub const DEFAULT_SLICE_SECS: i64 = 60;
pub const MAX_WINDOW_HOURS: i64 = 24;
/// The highest POV participation.
pub const MAX_PARTICIPATION: f64 = 0.5;
/// Length of one curve bucket.
pub const BUCKET_SECS: i64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Twap,
    Vwap,
    Pov,
}

impl Kind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Twap => "twap",
            Kind::Vwap => "vwap",
            Kind::Pov => "pov",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "twap" => Some(Kind::Twap),
            "vwap" => Some(Kind::Vwap),
            "pov" => Some(Kind::Pov),
            _ => None,
        }
    }
}

/// A quantity that is finite, not negative and in range.
fn good_qty(q: f64) -> bool {
    in_range(q) && q >= 0.0
}

/// A positive, finite price.
fn good_px(p: f64) -> bool {
    p.is_finite() && p > 0.0 && p <= MAX_ABS
}

/// `qty * num / den` in units, rounded down. 0 if `den` is not positive or the product overflows.
fn scale_units(qty_u: i128, num: i128, den: i128) -> i128 {
    if den <= 0 || num <= 0 {
        return 0;
    }
    match qty_u.checked_mul(num) {
        Some(p) => (p / den).min(qty_u),
        None => 0,
    }
}

/// Target quantity done by `now` when the slices are equal in time.
/// 0 before the start, the whole `qty` from the end on.
/// A target of 0.0 never means "done". The algo is done only when `now >= end`,
/// when the rest is within the tolerance, or on cancel.
pub fn twap_target(qty: f64, start: DateTime<Utc>, end: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    if !good_qty(qty) || end <= start {
        return 0.0;
    }
    let qty_u = to_units(qty);
    if now >= end {
        return from_units(qty_u);
    }
    let elapsed = now.signed_duration_since(start).num_milliseconds();
    let total = end.signed_duration_since(start).num_milliseconds();
    from_units(scale_units(qty_u, elapsed as i128, total as i128))
}

/// Shares of a session in 5-minute buckets. The sum is 1.
/// `wrap` is for a 24/7 venue: the curve repeats, so a window may cross the end of the curve.
#[derive(Debug, Clone, PartialEq)]
pub struct Curve {
    pub buckets: Vec<f64>,
    pub wrap: bool,
}

impl Curve {
    /// Build a curve. It fails for no buckets, a bad bucket (not finite or negative) or a zero sum.
    pub fn new(buckets: Vec<f64>, wrap: bool) -> Result<Curve, String> {
        let c = Curve { buckets, wrap };
        if c.is_usable() { Ok(c) } else { Err("curve needs finite, not negative buckets with a positive sum".into()) }
    }

    /// False for a curve that `share` cannot use. VWAP then falls back to TWAP; the caller should log it.
    pub fn is_usable(&self) -> bool {
        !self.buckets.is_empty()
            && self.buckets.iter().all(|b| b.is_finite() && *b >= 0.0)
            && self.buckets.iter().sum::<f64>() > 1e-12
    }

    /// The end of one pass of the curve.
    pub fn session_end(&self, session_start: DateTime<Utc>) -> DateTime<Utc> {
        let secs = (self.buckets.len() as i64).saturating_mul(BUCKET_SECS);
        session_start
            .checked_add_signed(chrono::Duration::seconds(secs))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }

    /// Cumulative share inside one pass: 0 before it, the total after it, linear inside a bucket.
    fn within(&self, ms: i64) -> f64 {
        if ms <= 0 {
            return 0.0;
        }
        let pos = ms as f64 / (BUCKET_SECS * 1000) as f64;
        let whole = (pos.floor() as usize).min(self.buckets.len());
        let before: f64 = self.buckets[..whole].iter().sum();
        match self.buckets.get(whole) {
            Some(b) => (before + b * pos.fract()).min(before + b),
            None => before,
        }
    }

    /// Cumulative share at `t`. A wrapping curve adds the whole total for each full pass.
    fn cumulative(&self, session_start: DateTime<Utc>, t: DateTime<Utc>) -> f64 {
        let ms = t.signed_duration_since(session_start).num_milliseconds();
        if !self.wrap {
            return self.within(ms);
        }
        let period = self.buckets.len() as i64 * BUCKET_SECS * 1000;
        let total: f64 = self.buckets.iter().sum();
        self.within(ms.rem_euclid(period)) + ms.div_euclid(period) as f64 * total
    }

    /// The part of the curve between two instants. 0 outside the session or for a bad curve.
    pub fn share(&self, session_start: DateTime<Utc>, from: DateTime<Utc>, to: DateTime<Utc>) -> f64 {
        if to <= from || !self.is_usable() {
            return 0.0;
        }
        let share = self.cumulative(session_start, to) - self.cumulative(session_start, from);
        if share.is_finite() { share.max(0.0) } else { 0.0 }
    }
}

/// True if `vwap_target` follows TWAP for this window: a bad curve or no curve share in the window.
pub fn vwap_is_fallback(curve: &Curve, session_start: DateTime<Utc>, start: DateTime<Utc>, end: DateTime<Utc>) -> bool {
    curve.share(session_start, start, end) <= 1e-12
}

/// A VWAP window must stay inside one pass of a session curve. A 24/7 curve wraps, so it has no limit.
pub fn validate_vwap_window(curve: &Curve, session_start: DateTime<Utc>, end: DateTime<Utc>) -> Result<(), String> {
    if !curve.wrap && end > curve.session_end(session_start) {
        return Err("vwap window must end inside one session".into());
    }
    Ok(())
}

/// The built-in curve. Flat for a 24/7 venue, else heavy at the open and the close.
pub fn default_curve(session_minutes: usize, round_the_clock: bool) -> Curve {
    // One bucket per 5 minutes, at least one for a short session.
    let n = if session_minutes == 0 { 0 } else { (session_minutes / 5).max(1) };
    let weights: Vec<f64> = (0..n)
        .map(|i| {
            if round_the_clock {
                1.0
            } else {
                let x = (2.0 * (i as f64 / n as f64 - 0.5)).abs();
                1.0 + 2.0 * x.powi(3)
            }
        })
        .collect();
    let sum: f64 = weights.iter().sum();
    Curve { buckets: weights.into_iter().map(|w| w / sum).collect(), wrap: round_the_clock }
}

/// Target quantity done by `now` when the slices follow the curve inside the window.
/// It falls back to TWAP if the curve has no share in the window (see `vwap_is_fallback`).
pub fn vwap_target(
    qty: f64,
    curve: &Curve,
    session_start: DateTime<Utc>,
    start: DateTime<Utc>,
    now: DateTime<Utc>,
    end: DateTime<Utc>,
) -> f64 {
    if !good_qty(qty) || end <= start {
        return 0.0;
    }
    let whole = curve.share(session_start, start, end);
    if vwap_is_fallback(curve, session_start, start, end) {
        return twap_target(qty, start, end, now);
    }
    let qty_u = to_units(qty);
    if now >= end {
        return from_units(qty_u);
    }
    let part = curve.share(session_start, start, now) / whole;
    let part = if part.is_finite() { part.clamp(0.0, 1.0) } else { 0.0 };
    from_units(((qty_u as f64 * part) as i128).min(qty_u))
}

/// Target quantity for POV: the set percent of the market volume since the start.
/// `None` for no volume, a bad volume or a bad participation.
pub fn pov_target(participation: f64, market_volume_since_start: f64) -> Option<f64> {
    if !good_participation(participation) || !good_qty(market_volume_since_start) || market_volume_since_start <= 0.0 {
        return None;
    }
    Some(from_units(to_units(participation * market_volume_since_start)))
}

fn good_participation(p: f64) -> bool {
    p.is_finite() && p > 0.0 && p <= MAX_PARTICIPATION
}

/// The next slice: `min(target - done, leaves)` rounded down to the lot.
/// 0 if the result is below `min_slice` or an input is bad.
pub fn slice_qty(target_cum: f64, done_or_working: f64, leaves: f64, lot: Option<f64>, min_slice: f64) -> f64 {
    if !good_qty(target_cum)
        || !good_qty(done_or_working)
        || !good_qty(leaves)
        || !good_qty(min_slice)
        || !lot.map_or(true, good_qty)
    {
        return 0.0;
    }
    let gap = to_units(target_cum) - to_units(done_or_working);
    let want = gap.min(to_units(leaves));
    let lot_u = lot.map(to_units).filter(|&l| l > 0).unwrap_or(1);
    let rounded = want / lot_u * lot_u;
    if rounded <= 0 || rounded < to_units(min_slice) {
        return 0.0;
    }
    from_units(rounded)
}

/// The most a POV pass may send: a guard against a volume spike.
/// `None` for no volume, a bad volume or a bad participation.
pub fn pov_spike_cap(participation: f64, last_minute_volume: f64) -> Option<f64> {
    if !good_participation(participation) || !good_qty(last_minute_volume) || last_minute_volume <= 0.0 {
        return None;
    }
    Some(from_units(to_units(participation * last_minute_volume * 2.0)))
}

/// The limit price of a child: buy at the ask, sell at the bid.
/// `None` if the touch is beyond the cap, or the quote is one-sided, crossed or not positive.
pub fn child_price(side: OrderSide, bid: f64, ask: f64, cap: Option<f64>) -> Option<f64> {
    if !good_px(bid) || !good_px(ask) || bid > ask || !cap.map_or(true, good_px) {
        return None;
    }
    match side {
        OrderSide::Buy => cap.map_or(true, |c| ask <= c).then_some(ask),
        OrderSide::Sell => cap.map_or(true, |c| bid >= c).then_some(bid),
    }
}

/// Cost against the arrival price in bps. Positive is a cost. `None` if the arrival price is not positive.
pub fn slippage_bps(side: OrderSide, avg_px: f64, arrival_px: f64) -> Option<f64> {
    if !good_px(arrival_px) || !good_px(avg_px) {
        return None;
    }
    let sign = match side {
        OrderSide::Buy => 1.0,
        OrderSide::Sell => -1.0,
    };
    let bps = sign * (avg_px - arrival_px) / arrival_px * 10000.0;
    bps.is_finite().then_some(bps)
}

/// Check an algo request at placement.
pub fn validate(
    kind: Kind,
    qty: f64,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
    participation: Option<f64>,
    slice_secs: i64,
) -> Result<(), String> {
    if !in_range(qty) || qty <= 0.0 {
        return Err("quantity must be positive".into());
    }
    if end <= start {
        return Err("end must be after start".into());
    }
    if end <= now {
        return Err("end must be in the future".into());
    }
    let window = end.signed_duration_since(start).num_seconds();
    if window > MAX_WINDOW_HOURS * 3600 {
        return Err(format!("window must be at most {MAX_WINDOW_HOURS} hours"));
    }
    if slice_secs < MIN_SLICE_SECS {
        return Err(format!("slice must be at least {MIN_SLICE_SECS} seconds"));
    }
    // Compared as `window / 2 < slice`, so a huge slice cannot overflow.
    if window / 2 < slice_secs {
        return Err("window must hold at least 2 slices".into());
    }
    match (kind, participation) {
        (Kind::Pov, None) => Err("pov needs a participation".into()),
        (Kind::Pov, Some(p)) if !good_participation(p) => {
            Err(format!("participation must be above 0 and at most {MAX_PARTICIPATION}"))
        }
        (Kind::Twap | Kind::Vwap, Some(_)) => Err("participation is only for pov".into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use rand::{rngs::StdRng, Rng, SeedableRng};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 8, 9, 0, 0).unwrap()
    }
    fn mins(m: i64) -> DateTime<Utc> {
        t0() + Duration::minutes(m)
    }

    #[test]
    fn twap_target_is_linear_and_clamped() {
        assert_eq!(twap_target(100.0, mins(0), mins(60), mins(-5)), 0.0);
        assert_eq!(twap_target(100.0, mins(0), mins(60), mins(30)), 50.0);
        assert_eq!(twap_target(100.0, mins(0), mins(60), mins(90)), 100.0);
    }

    #[test]
    fn default_curve_sums_to_one_and_is_u_shaped() {
        let c = default_curve(390, false);
        let n = c.buckets.len();
        assert_eq!(n, 78);
        assert!((c.buckets.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(c.buckets[0] > c.buckets[n / 2]);
        assert!(c.buckets[n - 1] > c.buckets[n / 2]);
        let flat = default_curve(1440, true);
        assert!(flat.buckets.iter().all(|b| (b - flat.buckets[0]).abs() < 1e-15));
        assert!((flat.buckets.iter().sum::<f64>() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn curve_share_over_the_whole_session_is_one() {
        let c = default_curve(390, false);
        assert!((c.share(mins(0), mins(0), mins(390)) - 1.0).abs() < 1e-12);
        assert!((c.share(mins(0), mins(-60), mins(500)) - 1.0).abs() < 1e-12);
        assert_eq!(c.share(mins(0), mins(400), mins(500)), 0.0);
    }

    #[test]
    fn vwap_target_follows_the_curve() {
        let c = Curve::new(vec![0.7, 0.1, 0.1, 0.1], false).unwrap();
        // The window is the whole 20-minute session. At 10 minutes the first bucket is done.
        let v = vwap_target(100.0, &c, mins(0), mins(0), mins(10), mins(20));
        assert!(v > 50.0, "{v}");
        assert!((v - 80.0).abs() < 1e-6);
        assert_eq!(vwap_target(100.0, &c, mins(0), mins(0), mins(20), mins(20)), 100.0);
    }

    #[test]
    fn vwap_target_falls_back_to_twap_when_the_window_has_no_curve() {
        let c = Curve::new(vec![0.5, 0.5], false).unwrap();
        // The window is after the session.
        let v = vwap_target(100.0, &c, mins(0), mins(60), mins(90), mins(120));
        assert_eq!(v, 50.0);
    }

    #[test]
    fn pov_target_is_the_percent_of_volume() {
        assert_eq!(pov_target(0.1, 1000.0), Some(100.0));
        assert_eq!(pov_target(0.0, 1000.0), None);
        assert_eq!(pov_target(0.6, 1000.0), None);
        assert_eq!(pov_target(0.1, f64::NAN), None);
        assert_eq!(pov_target(0.1, 0.0), None);
    }

    #[test]
    fn slice_qty_rounds_down_to_the_lot_and_caps_at_leaves() {
        assert_eq!(slice_qty(50.0, 3.0, 1000.0, Some(10.0), 10.0), 40.0);
        assert_eq!(slice_qty(50.0, 3.0, 25.0, Some(10.0), 10.0), 20.0);
        assert_eq!(slice_qty(50.0, 3.0, 25.0, None, 0.0), 25.0);
    }

    #[test]
    fn slice_below_min_is_zero() {
        assert_eq!(slice_qty(50.0, 45.0, 100.0, Some(1.0), 10.0), 0.0);
        assert_eq!(slice_qty(50.0, 60.0, 100.0, None, 0.0), 0.0);
        assert_eq!(slice_qty(f64::INFINITY, 0.0, 100.0, None, 0.0), 0.0);
    }

    #[test]
    fn pov_spike_cap_is_twice_the_share_of_the_last_minute() {
        assert_eq!(pov_spike_cap(0.1, 500.0), Some(100.0));
        assert_eq!(pov_spike_cap(0.1, f64::NAN), None);
        assert_eq!(pov_spike_cap(0.6, 500.0), None);
        assert_eq!(pov_spike_cap(0.1, 0.0), None);
    }

    #[test]
    fn child_price_buy_uses_ask_sell_uses_bid() {
        assert_eq!(child_price(OrderSide::Buy, 99.0, 100.0, None), Some(100.0));
        assert_eq!(child_price(OrderSide::Sell, 99.0, 100.0, None), Some(99.0));
        assert_eq!(child_price(OrderSide::Buy, 99.0, 100.0, Some(100.0)), Some(100.0));
    }

    #[test]
    fn child_price_waits_when_the_touch_is_beyond_the_cap() {
        assert_eq!(child_price(OrderSide::Buy, 100.0, 101.0, Some(100.0)), None);
        assert_eq!(child_price(OrderSide::Sell, 99.0, 100.0, Some(100.0)), None);
    }

    #[test]
    fn child_price_needs_a_two_sided_quote() {
        assert_eq!(child_price(OrderSide::Buy, 0.0, 100.0, None), None);
        assert_eq!(child_price(OrderSide::Sell, 99.0, 0.0, None), None);
        assert_eq!(child_price(OrderSide::Buy, f64::NAN, 100.0, None), None);
        assert_eq!(child_price(OrderSide::Buy, 101.0, 100.0, None), None);
    }

    #[test]
    fn slippage_sign_for_a_sell() {
        let s = slippage_bps(OrderSide::Sell, 99.0, 100.0).unwrap();
        assert!((s - 100.0).abs() < 1e-9);
        let b = slippage_bps(OrderSide::Buy, 101.0, 100.0).unwrap();
        assert!((b - 100.0).abs() < 1e-9);
        assert_eq!(slippage_bps(OrderSide::Buy, 101.0, 0.0), None);
        assert_eq!(slippage_bps(OrderSide::Buy, 0.0, 100.0), None);
        assert_eq!(slippage_bps(OrderSide::Buy, f64::NAN, 100.0), None);
    }

    #[test]
    fn validate_rules() {
        let now = mins(0);
        let ok = |k, p, s| validate(k, 100.0, mins(0), mins(60), now, p, s);
        assert!(ok(Kind::Twap, None, 60).is_ok());
        assert!(ok(Kind::Pov, Some(0.1), 60).is_ok());
        assert!(validate(Kind::Twap, 100.0, mins(60), mins(0), now, None, 60).is_err());
        assert!(validate(Kind::Twap, 100.0, mins(-60), mins(0), now, None, 60).is_err());
        assert!(validate(Kind::Twap, 100.0, mins(0), mins(25 * 60), now, None, 60).is_err());
        assert!(ok(Kind::Twap, None, 5).is_err());
        assert!(ok(Kind::Twap, None, 1801).is_err());
        assert!(ok(Kind::Twap, None, i64::MAX).is_err());
        assert!(ok(Kind::Pov, None, 60).is_err());
        assert!(ok(Kind::Pov, Some(0.6), 60).is_err());
        assert!(ok(Kind::Pov, Some(f64::NAN), 60).is_err());
        assert!(ok(Kind::Twap, Some(0.1), 60).is_err());
        assert!(ok(Kind::Vwap, Some(0.1), 60).is_err());
        assert!(validate(Kind::Twap, f64::NAN, mins(0), mins(60), now, None, 60).is_err());
        assert!(validate(Kind::Twap, 0.0, mins(0), mins(60), now, None, 60).is_err());
    }

    #[test]
    fn round_the_clock_window_across_midnight_follows_the_curve() {
        // 24/7 curve from 00:00: heavy in the first hours, light later.
        let mut b = vec![0.0; 288];
        b[0..12].fill(0.05);
        b[12..].fill(0.4 / 276.0);
        let c = Curve::new(b, true).unwrap();
        let s0 = mins(-9 * 60); // 00:00
        let (start, end) = (mins(3 * 60), mins(27 * 60)); // 12:00 to 12:00
        let mid = vwap_target(100.0, &c, s0, start, mins(15 * 60), end); // 00:00
        let share = c.share(s0, start, mins(15 * 60)) / c.share(s0, start, end);
        assert!((mid - 100.0 * share).abs() < 1e-4, "{mid}");
        assert!(mid > 0.0 && mid < 100.0);
        assert!(vwap_target(100.0, &c, s0, start, mins(27 * 60 - 1), end) < 100.0);
        assert_eq!(vwap_target(100.0, &c, s0, start, end, end), 100.0);
        assert!(!vwap_is_fallback(&c, s0, start, end));
        assert!(validate_vwap_window(&c, s0, end).is_ok());
    }

    #[test]
    fn equity_window_over_two_sessions_is_refused() {
        let c = default_curve(390, false);
        // Session 09:00 to 15:30. A window to the next day is refused; one inside is fine.
        assert!(validate_vwap_window(&c, mins(0), mins(24 * 60)).is_err());
        assert!(validate_vwap_window(&c, mins(0), mins(390)).is_ok());
    }

    #[test]
    fn bad_curves_are_refused_and_flagged_as_fallback() {
        for b in [vec![], vec![0.0, 0.0], vec![0.5, f64::NAN], vec![1.5, -0.5]] {
            assert!(Curve::new(b.clone(), false).is_err());
            let c = Curve { buckets: b, wrap: false };
            assert!(!c.is_usable());
            assert!(vwap_is_fallback(&c, mins(0), mins(0), mins(60)));
            assert_eq!(vwap_target(100.0, &c, mins(0), mins(0), mins(30), mins(60)), 50.0);
        }
    }

    #[test]
    fn kind_round_trip() {
        for k in [Kind::Twap, Kind::Vwap, Kind::Pov] {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
        assert_eq!(Kind::parse("x"), None);
    }

    #[test]
    fn bad_inputs_give_zero_and_do_not_panic() {
        for q in [f64::NAN, f64::INFINITY, -1.0, 1e300] {
            assert_eq!(twap_target(q, mins(0), mins(60), mins(30)), 0.0);
            assert_eq!(pov_target(0.1, q), None);
            assert_eq!(slice_qty(q, 0.0, 1.0, None, 0.0), 0.0);
        }
        // An extreme window does not overflow.
        let far = Utc.with_ymd_and_hms(9999, 1, 1, 0, 0, 0).unwrap();
        let early = Utc.with_ymd_and_hms(1000, 1, 1, 0, 0, 0).unwrap();
        let v = twap_target(1e12, early, far, mins(0));
        assert!((0.0..=1e12).contains(&v));
    }

    // Seeded random cases for the rules that must always hold.
    #[test]
    fn random_targets_are_bounded_monotonic_and_exact_at_the_end() {
        let mut rng = StdRng::seed_from_u64(31);
        for _ in 0..300 {
            let qty = (rng.gen_range(1..1_000_000_000i64) as f64) / 1000.0;
            let len = rng.gen_range(1..=600i64);
            let start = mins(rng.gen_range(-30..30));
            let end = start + Duration::minutes(len);
            let curve = if rng.gen_bool(0.5) {
                default_curve(rng.gen_range(1..800), rng.gen_bool(0.3))
            } else {
                let n = rng.gen_range(1..40);
                let w: Vec<f64> = (0..n).map(|_| rng.gen_range(0.0..1.0)).collect();
                let s: f64 = w.iter().sum::<f64>().max(1e-9);
                Curve { buckets: w.into_iter().map(|x| x / s).collect(), wrap: rng.gen_bool(0.3) }
            };
            let session = mins(rng.gen_range(-20..20));
            let (mut pt, mut pv) = (0.0, 0.0);
            for step in -5..=(len + 5) {
                let now = start + Duration::seconds(step * 37);
                let t = twap_target(qty, start, end, now);
                let v = vwap_target(qty, &curve, session, start, now, end);
                assert!(t <= qty && v <= qty, "above qty");
                assert!(t >= pt && v >= pv, "not monotonic");
                (pt, pv) = (t, v);
            }
            let after = end + Duration::seconds(1);
            assert_eq!(twap_target(qty, start, end, after), from_units(to_units(qty)));
            assert_eq!(vwap_target(qty, &curve, session, start, after, end), from_units(to_units(qty)));
        }
    }

    #[test]
    fn random_slices_respect_lot_leaves_and_min() {
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..2000 {
            let target = rng.gen_range(0..100_000i64) as f64 / 100.0;
            let done = rng.gen_range(0..100_000i64) as f64 / 100.0;
            let leaves = rng.gen_range(0..100_000i64) as f64 / 100.0;
            let lot = if rng.gen_bool(0.5) { Some(rng.gen_range(1..500i64) as f64 / 100.0) } else { None };
            let min = rng.gen_range(0..300i64) as f64 / 100.0;
            let s = slice_qty(target, done, leaves, lot, min);
            assert!(s >= 0.0 && s <= leaves + 1e-9);
            if s > 0.0 {
                assert!(done + s <= target + 1e-9);
                assert!(s + 1e-9 >= min);
                let l = lot.map(to_units).filter(|&l| l > 0).unwrap_or(1);
                assert_eq!(to_units(s) % l, 0);
            }
        }
    }
}
