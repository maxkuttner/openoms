//! Databento's historical API, shared by every Databento dataset the OMS reads.
//!
//! Closes come from one `ohlcv-1d` bar. Bar history comes from `ohlcv-*` bars, asked newest first in chunks.
//! The answers are JSON lines. 64-bit fields come as strings. Prices are fixed-point 1e-9.

use chrono::{DateTime, Utc};
use databento::dbn::UNDEF_PRICE;

use crate::md::bars::{Bar, BarOrigin, BarTier, FetchError};

/// Databento's historical timeseries endpoint (HTTP, basic auth with the key).
const HIST_URL: &str = "https://hist.databento.com/v0/timeseries.get_range";

/// A historical query on [`HIST_URL`], percent-encoded (OSI roots are space-padded).
pub(crate) fn hist_url(query: &[(&'static str, String)]) -> String {
    let enc = |v: &str| {
        v.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let q: Vec<String> = query.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect();
    format!("{HIST_URL}?{}", q.join("&"))
}

/// One symbol's `ohlcv-1d` bar of `session` in `dataset`, as JSON lines.
/// Daily bars are dated by UTC day.
pub(crate) fn daily_close_query(dataset: &str, raw_symbol: &str, session: chrono::NaiveDate) -> Vec<(&'static str, String)> {
    vec![
        ("dataset", dataset.to_string()),
        ("schema", "ohlcv-1d".to_string()),
        ("stype_in", "raw_symbol".to_string()),
        ("symbols", raw_symbol.to_string()),
        ("start", session.to_string()),
        ("end", (session + chrono::Duration::days(1)).to_string()),
        ("encoding", "json".to_string()),
    ]
}

/// A JSON-lines number: a string or a plain number.
fn num(v: &serde_json::Value) -> Option<i128> {
    match v {
        serde_json::Value::String(s) => s.parse::<i128>().ok(),
        other => other.as_i64().map(i128::from),
    }
}

/// The close of the bar dated `session` in a JSON-lines answer.
/// A non-record line (an error `{"detail": …}`) is an error.
pub(crate) fn parse_daily_close(body: &str, session: chrono::NaiveDate) -> Result<Option<f64>, String> {
    let want = (crate::md::closes::utc_day_ms(session) as i128) * 1_000_000;
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rec: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("Databento answer unreadable: {e}"))?;
        if let Some(detail) = rec.get("detail") {
            return Err(format!("Databento: {detail}"));
        }
        if rec["hd"].get("ts_event").and_then(num) != Some(want) {
            continue;
        }
        let close = num(&rec["close"]).filter(|c| *c != UNDEF_PRICE as i128).map(|c| c as f64 / 1e9);
        return Ok(close);
    }
    Ok(None)
}

/// The `ohlcv` schema of a stored tier.
pub(crate) fn bar_schema(tier: BarTier) -> &'static str {
    match tier {
        BarTier::M1 => "ohlcv-1m",
        BarTier::H1 => "ohlcv-1h",
        BarTier::D1 => "ohlcv-1d",
    }
}

/// The historical request for one symbol's bars of `tier` in `[from, to)`.
pub(crate) fn bars_url(dataset: &str, raw_symbol: &str, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    let iso = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    hist_url(&[
        ("dataset", dataset.to_string()),
        ("schema", bar_schema(tier).to_string()),
        ("stype_in", "raw_symbol".to_string()),
        ("symbols", raw_symbol.to_string()),
        ("start", iso(from)),
        ("end", iso(to)),
        ("encoding", "json".to_string()),
    ])
}

/// The bars of a JSON-lines `ohlcv` answer, under `product`. `ts_event` is the bar's start in ns.
/// A line without a record (an error `{"detail": …}`) is an error.
pub(crate) fn parse_bars(body: &str, product: &str) -> Result<Vec<Bar>, String> {
    let mut out = Vec::new();
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rec: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("Databento answer unreadable: {e}"))?;
        if let Some(detail) = rec.get("detail") {
            return Err(format!("Databento: {detail}"));
        }
        let price = |k: &str| num(&rec[k]).filter(|p| *p != UNDEF_PRICE as i128).map(|p| p as f64 / 1e9);
        let ts = rec["hd"].get("ts_event").and_then(num).ok_or("Databento bar without a time")?;
        let open_time = DateTime::from_timestamp_millis((ts / 1_000_000) as i64).ok_or("Databento bar time out of range")?;
        let (Some(open), Some(high), Some(low), Some(close)) = (price("open"), price("high"), price("low"), price("close")) else { continue };
        out.push(Bar { open_time, open, high, low, close, volume: num(&rec["volume"]).map(|v| v as f64), origin: BarOrigin::Venue, product: product.to_string() });
    }
    out.sort_by_key(|b| b.open_time);
    Ok(out)
}

/// One Databento request's answer.
pub(crate) enum Chunk {
    Bars(Vec<Bar>),
    /// The range starts before Databento's history of the dataset: nothing older exists.
    BeforeHistory,
    Failed(String),
}

/// What a Databento bar answer means. Out-of-range answers (422) are not failures.
/// A start before the dataset's history ends the history.
/// An end past what is published yet is an empty answer. It is asked again once the range is no longer recent (see the bars service).
pub(crate) fn classify(status: reqwest::StatusCode, body: &str, product: &str) -> Chunk {
    if status.is_success() {
        return match parse_bars(body, product) {
            Ok(b) => Chunk::Bars(b),
            Err(e) => Chunk::Failed(e),
        };
    }
    if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        if body.contains("before_available_start") {
            return Chunk::BeforeHistory;
        }
        if body.contains("after_available_end") {
            return Chunk::Bars(Vec::new());
        }
    }
    Chunk::Failed(format!("Databento answered {status}: {}", parse_bars(body, product).err().unwrap_or_default()))
}

/// One historical client for a dataset, on one API key.
pub(crate) struct Hist {
    pub api_key: String,
    pub http: reqwest::Client,
    pub dataset: &'static str,
    pub product: &'static str,
}

impl Hist {
    pub(crate) fn new(api_key: String, dataset: &'static str, product: &'static str) -> Self {
        Self { api_key, http: crate::md::closes::http_client(), dataset, product }
    }

    /// The close of `session` from the daily bar dated that UTC day. `Ok(None)` means no bar.
    pub(crate) async fn daily_close(&self, raw: &str, session: chrono::NaiveDate) -> Result<Option<f64>, String> {
        let resp = self
            .http
            .get(hist_url(&daily_close_query(self.dataset, raw, session)))
            .basic_auth(&self.api_key, Some(""))
            .send()
            .await
            .map_err(|e| format!("Databento close request failed: {e}"))?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err("Databento rate limited (429); retrying later".into());
        }
        let status = resp.status();
        let body = resp.text().await.map_err(|e| format!("Databento answer unreadable: {e}"))?;
        if !status.is_success() {
            // The body is `{"detail": …}`. It never holds the key.
            return Err(format!("Databento answered {status}: {}", parse_daily_close(&body, session).err().unwrap_or_default()));
        }
        parse_daily_close(&body, session)
    }

    /// Bars of `tier` in `[from, to)`, asked newest first.
    /// A failure keeps the newer bars and says from where on they are complete.
    /// Databento saying the range starts before its history ends the listing's history there.
    pub(crate) async fn bars(&self, raw: &str, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, FetchError> {
        let mut out: Vec<Bar> = Vec::new();
        // Answered so far: [answered_from, to).
        let mut answered_from = to;
        for (start, end) in crate::md::bars::request_chunks(tier, from, to).into_iter().rev() {
            match self.chunk(raw, tier, start, end).await {
                Chunk::Bars(page) => out.extend(page.into_iter().filter(|b| b.open_time >= from && b.open_time < to)),
                Chunk::BeforeHistory => break,
                Chunk::Failed(message) => {
                    out.sort_by_key(|b| b.open_time);
                    let covered = (answered_from < to).then_some((answered_from, to));
                    return Err(FetchError::partial(message, out, covered));
                }
            }
            answered_from = start;
        }
        out.sort_by_key(|b| b.open_time);
        Ok(out)
    }

    async fn chunk(&self, raw: &str, tier: BarTier, start: DateTime<Utc>, end: DateTime<Utc>) -> Chunk {
        let url = bars_url(self.dataset, raw, tier, start, end);
        let resp = match self.http.get(url).basic_auth(&self.api_key, Some("")).send().await {
            Ok(r) => r,
            Err(e) => return Chunk::Failed(format!("Databento bar request failed: {e}")),
        };
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Chunk::Failed("Databento rate limited (429); retrying later".into());
        }
        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) => return Chunk::Failed(format!("Databento answer unreadable: {e}")),
        };
        classify(status, &body, self.product)
    }
}
