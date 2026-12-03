//! Chart bars: the bar sizes, the stored tiers, and `BarSource`.
//! Pure functions bucket and aggregate a stored tier into larger bars.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use dataprovider::InstrumentRef;

/// Every bar size that the chart offers. The smallest is one minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BarSize {
    M1,
    M3,
    M5,
    M15,
    M30,
    H1,
    H2,
    H4,
    H8,
    H12,
    D1,
    D3,
    W1,
    Mo1,
}

/// The stored tiers. Every other size derives from one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BarTier {
    M1,
    H1,
    D1,
}

/// Whether the venue supplied a bar or the OMS built it from trades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarOrigin {
    Venue,
    Built,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub open_time: DateTime<Utc>,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: Option<f64>,
    pub origin: BarOrigin,
    pub product: String,
}

/// A history fetch that stopped early.
/// A request failed, or a pacing wait was too long to hold the caller.
/// It holds the bars it got and the range they fully cover.
/// The caller keeps them and asks again for the rest.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchError {
    pub message: String,
    /// Bars fetched before the stop, inside the requested range.
    pub partial: Vec<Bar>,
    /// The part `[a, b)` of the requested range that `partial` fully answers.
    /// No other bars exist there. `None` means nothing was answered.
    pub covered: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl FetchError {
    /// Creates a stop after `partial` answered `covered`.
    pub fn partial(message: impl Into<String>, partial: Vec<Bar>, covered: Option<(DateTime<Utc>, DateTime<Utc>)>) -> Self {
        Self { message: message.into(), partial, covered }
    }
}

impl From<String> for FetchError {
    fn from(message: String) -> Self {
        Self { message, partial: Vec::new(), covered: None }
    }
}

impl From<&str> for FetchError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// How one data product fetches bar history.
#[async_trait]
pub trait BarSource: Send + Sync {
    /// The code of the product that this source serves (see `products::products()`).
    fn product(&self) -> &'static str;
    /// Returns venue bars of `tier` with open time in `[from, to)`, oldest first.
    /// Each bar has origin `Venue` and product `self.product()`.
    /// For `D1`, the open time is the session date at 00:00 UTC.
    /// `Err` means the fetch failed or stopped early; [`FetchError`] keeps what it got.
    /// An empty list means the range has no data.
    async fn bars(&self, inst: &InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, FetchError>;
}

/// The active bar sources, by product code. Cloning is cheap.
#[derive(Clone, Default)]
pub struct BarSources(Arc<RwLock<HashMap<&'static str, Arc<dyn BarSource>>>>);

impl BarSources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the source for its product. It replaces an existing one.
    pub fn set(&self, source: Arc<dyn BarSource>) {
        self.0.write().unwrap().insert(source.product(), source);
    }

    /// Removes the source for `product`.
    pub fn remove(&self, product: &str) {
        self.0.write().unwrap().remove(product);
    }

    pub fn get(&self, product: &str) -> Option<Arc<dyn BarSource>> {
        self.0.read().unwrap().get(product).cloned()
    }
}

const SIZES: [(BarSize, &str); 14] = [
    (BarSize::M1, "1m"),
    (BarSize::M3, "3m"),
    (BarSize::M5, "5m"),
    (BarSize::M15, "15m"),
    (BarSize::M30, "30m"),
    (BarSize::H1, "1h"),
    (BarSize::H2, "2h"),
    (BarSize::H4, "4h"),
    (BarSize::H8, "8h"),
    (BarSize::H12, "12h"),
    (BarSize::D1, "1D"),
    (BarSize::D3, "3D"),
    (BarSize::W1, "1W"),
    (BarSize::Mo1, "1M"),
];

impl BarSize {
    pub fn parse(s: &str) -> Option<Self> {
        SIZES.iter().find(|(_, n)| *n == s).map(|(b, _)| *b)
    }

    pub fn as_str(&self) -> &'static str {
        SIZES.iter().find(|(b, _)| b == self).map(|(_, n)| *n).unwrap()
    }

    /// The stored tier that this size is built from.
    pub fn tier(&self) -> BarTier {
        use BarSize::*;
        match self {
            M1 | M3 | M5 | M15 | M30 => BarTier::M1,
            H1 | H2 | H4 | H8 | H12 => BarTier::H1,
            D1 | D3 | W1 | Mo1 => BarTier::D1,
        }
    }

    /// The nominal length of one bar. It is exact for minute and hour sizes.
    /// It is 1, 3 and 7 days for 1D, 3D and 1W, and 31 days for 1M.
    /// Use it as an upper bound to size a range.
    pub fn span(&self) -> Duration {
        match self.seconds() {
            Some(s) => Duration::seconds(s),
            None => Duration::days(match self {
                BarSize::D3 => 3,
                BarSize::W1 => 7,
                BarSize::Mo1 => 31,
                _ => 1,
            }),
        }
    }

    /// The length in seconds, for the fixed-length (minute and hour) sizes.
    fn seconds(&self) -> Option<i64> {
        use BarSize::*;
        Some(match self {
            M1 => 60,
            M3 => 180,
            M5 => 300,
            M15 => 900,
            M30 => 1800,
            H1 => 3600,
            H2 => 7200,
            H4 => 14_400,
            H8 => 28_800,
            H12 => 43_200,
            D1 | D3 | W1 | Mo1 => return None,
        })
    }
}

impl BarTier {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1m" => Some(BarTier::M1),
            "1h" => Some(BarTier::H1),
            "1d" => Some(BarTier::D1),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BarTier::M1 => "1m",
            BarTier::H1 => "1h",
            BarTier::D1 => "1d",
        }
    }
}

impl BarOrigin {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "venue" => Some(BarOrigin::Venue),
            "built" => Some(BarOrigin::Built),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BarOrigin::Venue => "venue",
            BarOrigin::Built => "built",
        }
    }
}

/// The longest span that one history request may cover for `tier`.
/// It is 1 day for 1m, 1 month for 1h and 1 year for 1D. IBKR and Databento both allow it.
pub fn max_request_span(tier: BarTier) -> Duration {
    match tier {
        BarTier::M1 => Duration::days(1),
        BarTier::H1 => Duration::days(30),
        BarTier::D1 => Duration::days(360),
    }
}

/// Cuts `[from, to)` into consecutive request windows of at most [`max_request_span`].
pub fn request_chunks(tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let span = max_request_span(tier);
    let mut out = Vec::new();
    let mut start = from;
    while start < to {
        let end = (start + span).min(to);
        out.push((start, end));
        start = end;
    }
    out
}

/// The start of the UTC bucket that holds `t`, for minute and hour sizes.
/// Buckets align to the Unix epoch, so every size divides the UTC day.
/// Day-based sizes (D1, D3, W1, Mo1) follow session dates, not UTC time.
/// For those sizes this returns midnight of the UTC day.
/// Callers should use [`day_bucket_start`] for those sizes.
pub fn bucket_start(size: BarSize, t: DateTime<Utc>) -> DateTime<Utc> {
    let secs = size.seconds().unwrap_or(86_400);
    let ts = t.timestamp().div_euclid(secs) * secs;
    Utc.timestamp_opt(ts, 0).single().expect("in range")
}

/// The start (a session date) of the D1, D3, W1 or Mo1 bucket that holds `session`.
/// D1 is the date itself. D3 counts Unix-epoch days in groups of 3.
/// W1 starts on Monday. Mo1 starts on the 1st.
/// Minute and hour sizes return the date unchanged.
pub fn day_bucket_start(size: BarSize, session: NaiveDate) -> NaiveDate {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    match size {
        BarSize::D3 => {
            let days = (session - epoch).num_days();
            epoch + Duration::days(days.div_euclid(3) * 3)
        }
        BarSize::W1 => session - Duration::days(session.weekday().num_days_from_monday() as i64),
        BarSize::Mo1 => session.with_day(1).unwrap(),
        _ => session,
    }
}

/// The start of the `size` bucket that holds `t`.
/// Minute and hour sizes use [`bucket_start`].
/// Other sizes use midnight UTC of [`day_bucket_start`] for `t`'s date.
pub fn bucket_key(size: BarSize, t: DateTime<Utc>) -> DateTime<Utc> {
    if size.seconds().is_some() {
        bucket_start(size, t)
    } else {
        let d = day_bucket_start(size, t.date_naive());
        Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
    }
}

/// Builds `size` bars from `tier_bars`. They must be of `size.tier()`, sorted by open time.
/// - open: the first open. High and low: the extremes. Close: the last close.
/// - volume: the sum, or `None` if any input has none.
/// - origin: `Built` if any input is built.
/// - product: the last input's product.
///
/// Day-based buckets use each bar's date as its session date.
pub fn aggregate(size: BarSize, tier_bars: &[Bar]) -> Vec<Bar> {
    let mut out: Vec<Bar> = Vec::new();
    let mut cur: Option<DateTime<Utc>> = None;
    for b in tier_bars {
        let k = bucket_key(size, b.open_time);
        match out.last_mut() {
            Some(a) if cur == Some(k) => {
                a.high = a.high.max(b.high);
                a.low = a.low.min(b.low);
                a.close = b.close;
                a.volume = a.volume.zip(b.volume).map(|(x, y)| x + y);
                if b.origin == BarOrigin::Built {
                    a.origin = BarOrigin::Built;
                }
                a.product = b.product.clone();
            }
            _ => {
                cur = Some(k);
                out.push(Bar { open_time: k, ..b.clone() });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }
    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }
    fn bar(t: &str, o: f64, h: f64, l: f64, c: f64, v: Option<f64>) -> Bar {
        Bar {
            open_time: at(t),
            open: o,
            high: h,
            low: l,
            close: c,
            volume: v,
            origin: BarOrigin::Venue,
            product: "p".into(),
        }
    }

    #[test]
    fn parse_round_trips_every_size() {
        let all = ["1m", "3m", "5m", "15m", "30m", "1h", "2h", "4h", "8h", "12h", "1D", "3D", "1W", "1M"];
        for s in all {
            assert_eq!(BarSize::parse(s).unwrap().as_str(), s);
        }
        assert_eq!(BarSize::parse("2m"), None);
        assert_eq!(BarSize::Mo1.as_str(), "1M");
    }

    #[test]
    fn tiers_follow_the_spec() {
        assert_eq!(BarSize::M15.tier(), BarTier::M1);
        assert_eq!(BarSize::H4.tier(), BarTier::H1);
        assert_eq!(BarSize::W1.tier(), BarTier::D1);
        assert_eq!(BarTier::H1.as_str(), "1h");
        assert_eq!(BarOrigin::Built.as_str(), "built");
    }

    #[test]
    fn span_is_nominal_bar_length() {
        assert_eq!(BarSize::M15.span(), Duration::minutes(15));
        assert_eq!(BarSize::H4.span(), Duration::hours(4));
        assert_eq!(BarSize::W1.span(), Duration::days(7));
        assert_eq!(BarSize::Mo1.span(), Duration::days(31));
    }

    #[test]
    fn four_hour_buckets_align_to_utc() {
        assert_eq!(bucket_start(BarSize::H4, at("2026-12-01T05:30:00Z")), at("2026-12-01T04:00:00Z"));
    }

    #[test]
    fn week_starts_monday() {
        assert_eq!(day_bucket_start(BarSize::W1, d("2026-12-03")), d("2026-11-30"));
    }

    #[test]
    fn month_starts_on_the_first() {
        assert_eq!(day_bucket_start(BarSize::Mo1, d("2026-12-17")), d("2026-12-01"));
        assert_eq!(day_bucket_start(BarSize::D1, d("2026-12-17")), d("2026-12-17"));
    }

    #[test]
    fn three_day_counts_from_epoch() {
        assert_eq!(day_bucket_start(BarSize::D3, d("1970-01-04")), d("1970-01-04"));
        assert_eq!(day_bucket_start(BarSize::D3, d("1970-01-06")), d("1970-01-04"));
    }

    #[test]
    fn aggregate_ohlcv() {
        let bars = [
            bar("2026-12-01T10:00:00Z", 1.0, 5.0, 0.5, 2.0, Some(1.0)),
            bar("2026-12-01T10:01:00Z", 2.0, 9.0, 1.5, 3.0, Some(2.0)),
            bar("2026-12-01T10:02:00Z", 3.0, 4.0, 0.2, 3.5, Some(4.0)),
        ];
        let out = aggregate(BarSize::M3, &bars);
        assert_eq!(out.len(), 1);
        let b = &out[0];
        assert_eq!(b.open_time, at("2026-12-01T10:00:00Z"));
        assert_eq!((b.open, b.high, b.low, b.close), (1.0, 9.0, 0.2, 3.5));
        assert_eq!(b.volume, Some(7.0));
    }

    #[test]
    fn aggregate_splits_buckets_and_flags_built() {
        let mut bars = vec![
            bar("2026-12-01T10:02:00Z", 1.0, 1.0, 1.0, 1.0, Some(1.0)),
            bar("2026-12-01T10:03:00Z", 2.0, 2.0, 2.0, 2.0, Some(1.0)),
        ];
        bars[1].origin = BarOrigin::Built;
        bars[1].product = "q".into();
        let out = aggregate(BarSize::M3, &bars);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].origin, BarOrigin::Built);
        let one = aggregate(BarSize::M5, &bars);
        assert_eq!(one.len(), 1);
        assert_eq!((one[0].origin, one[0].product.as_str()), (BarOrigin::Built, "q"));
    }

    #[test]
    fn missing_volume_stays_none() {
        let bars = [
            bar("2026-12-01T10:00:00Z", 1.0, 1.0, 1.0, 1.0, Some(1.0)),
            bar("2026-12-01T10:01:00Z", 1.0, 1.0, 1.0, 1.0, None),
        ];
        assert_eq!(aggregate(BarSize::M3, &bars)[0].volume, None);
    }
}
