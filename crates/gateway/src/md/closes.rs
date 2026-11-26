//! Official daily closes: what a connector can tell about a venue session's
//! closing price. The core walks the venue's ordered products, asks each
//! registered [`CloseSource`] in turn, and stores the first answer.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::NaiveDate;
use dataprovider::InstrumentRef;

/// What a close number is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseKind {
    /// A futures settlement price.
    Settlement,
    /// A stock or option official closing price.
    OfficialClose,
    /// The 00:00 UTC daily candle close of a 24/7 market.
    UtcClose,
}

impl CloseKind {
    /// The value stored in `daily_close.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            CloseKind::Settlement => "settlement",
            CloseKind::OfficialClose => "official_close",
            CloseKind::UtcClose => "utc_close",
        }
    }
}

/// One data product's way of fetching a session's close.
#[async_trait]
pub trait CloseSource: Send + Sync {
    /// The product code (see `products::products()`) this source serves.
    fn product(&self) -> &'static str;
    /// The official close of `session` for `inst`. `Ok(None)` = not available
    /// (yet, or this source does not know it); `Err` = the fetch itself failed.
    async fn close(&self, inst: &InstrumentRef, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, String>;
}

/// The close sources currently live, by product code. Cheap to clone; the
/// reload path replaces entries as connections come and go.
#[derive(Clone, Default)]
pub struct CloseSources(Arc<RwLock<HashMap<&'static str, Arc<dyn CloseSource>>>>);

impl CloseSources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register (or replace) the source for its product.
    pub fn set(&self, source: Arc<dyn CloseSource>) {
        self.0.write().unwrap().insert(source.product(), source);
    }

    /// Drop the source for `product`.
    pub fn remove(&self, product: &str) {
        self.0.write().unwrap().remove(product);
    }

    pub fn get(&self, product: &str) -> Option<Arc<dyn CloseSource>> {
        self.0.read().unwrap().get(product).cloned()
    }
}

impl CloseKind {
    /// The kind an instrument's close normally is: futures settle, spot crypto
    /// closes at the UTC candle, everything else has an official close. A
    /// source may still report otherwise.
    pub fn for_instrument(inst: &InstrumentRef) -> CloseKind {
        match (inst.instrument_class.as_deref(), inst.asset_class.as_deref()) {
            (Some("FUTURE"), _) => CloseKind::Settlement,
            (Some("SPOT"), Some("CRYPTO")) => CloseKind::UtcClose,
            _ => CloseKind::OfficialClose,
        }
    }
}

/// Midnight UTC of `session`, in milliseconds: the open time a 24/7 market's
/// daily candle for that date carries.
pub(crate) fn utc_day_ms(session: NaiveDate) -> i64 {
    session.and_hms_opt(0, 0, 0).expect("midnight exists").and_utc().timestamp_millis()
}

/// A JSON number, or a number in a string (how exchanges send prices).
pub(crate) fn json_f64(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::String(s) => s.parse().ok(),
        other => other.as_f64(),
    }
}

/// How often a rate-limited (429) close request is retried, and the first wait.
const RATE_LIMIT_RETRIES: u32 = 3;
const RATE_LIMIT_FIRST_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// A `Retry-After` longer than this is not waited out here: the close is
/// retried on the scheduler's next pass instead.
const RATE_LIMIT_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long to wait before retry `attempt` (0-based) of a 429: the venue's
/// `Retry-After` seconds when it sends one, else doubling from one second.
/// `None` = do not wait that long here.
pub(crate) fn rate_limit_wait(retry_after: Option<&str>, attempt: u32) -> Option<std::time::Duration> {
    let wait = match retry_after.and_then(|s| s.trim().parse::<u64>().ok()) {
        Some(secs) => std::time::Duration::from_secs(secs),
        None => RATE_LIMIT_FIRST_WAIT * 2u32.saturating_pow(attempt),
    };
    (wait <= RATE_LIMIT_MAX_WAIT).then_some(wait)
}

/// One public GET for a close, as JSON. A 429 is waited out (see
/// [`rate_limit_wait`]) a few times; any other answer, success or not, is
/// returned as its body when it is JSON (venues explain errors in it), else an error.
pub(crate) async fn get_json(http: &reqwest::Client, url: &str) -> Result<serde_json::Value, String> {
    let mut attempt = 0;
    loop {
        let resp = http.get(url).send().await.map_err(|e| format!("close request failed: {e}"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = resp.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(str::to_string);
            match rate_limit_wait(retry_after.as_deref(), attempt).filter(|_| attempt < RATE_LIMIT_RETRIES) {
                Some(wait) => {
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                    continue;
                }
                None => return Err("rate limited (429); retrying later".into()),
            }
        }
        let text = resp.text().await.map_err(|e| format!("close response unreadable: {e}"))?;
        return serde_json::from_str(&text).map_err(|_| format!("close request answered {status} with no JSON"));
    }
}

/// The HTTP client close sources share: short timeout, one request per close.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limit_waits_as_told_or_doubles() {
        use std::time::Duration;
        assert_eq!(rate_limit_wait(Some("2"), 0), Some(Duration::from_secs(2)));
        assert_eq!(rate_limit_wait(None, 0), Some(Duration::from_secs(1)));
        assert_eq!(rate_limit_wait(None, 2), Some(Duration::from_secs(4)));
        assert_eq!(rate_limit_wait(Some("600"), 0), None, "too long to wait here: the scheduler retries");
    }

    #[test]
    fn utc_day_ms_is_midnight() {
        assert_eq!(utc_day_ms(NaiveDate::from_ymd_opt(2026, 11, 24).unwrap()), 1_795_478_400_000);
    }
}
