//! Read the newest messages of the OMS Kafka topics. Pure logic only.
//! All broker I/O sits behind `KafkaSource`, so tests need no broker.

use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::kafka::KafkaConfig;
use crate::kafka_outbox::OutboxRecord;

pub const MAX_PAYLOAD: usize = 16 * 1024;
pub const MAX_HEADER: usize = 1024;
pub const MAX_LIMIT: usize = 1000;
pub const DEFAULT_PER_PARTITION: usize = 200;
pub const MAX_PER_PARTITION: usize = 1000;

// ---------- topics ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum KafkaKind {
    Orders,
    Fills,
    Positions,
    Alerts,
}

const ALL_KINDS: [KafkaKind; 4] = [KafkaKind::Orders, KafkaKind::Fills, KafkaKind::Positions, KafkaKind::Alerts];

impl KafkaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            KafkaKind::Orders => "orders",
            KafkaKind::Fills => "fills",
            KafkaKind::Positions => "positions",
            KafkaKind::Alerts => "alerts",
        }
    }

    pub fn parse(s: &str) -> Option<KafkaKind> {
        ALL_KINDS.into_iter().find(|k| k.as_str() == s)
    }
}

pub fn topic_for(kind: KafkaKind, cfg: &KafkaConfig) -> &str {
    match kind {
        KafkaKind::Orders => &cfg.orders_topic,
        KafkaKind::Fills => &cfg.fills_topic,
        KafkaKind::Positions => &cfg.positions_topic,
        KafkaKind::Alerts => &cfg.alerts_topic,
    }
}

pub fn kind_of(topic: &str, cfg: &KafkaConfig) -> Option<KafkaKind> {
    ALL_KINDS.into_iter().find(|k| topic_for(*k, cfg) == topic)
}

/// The `topic` filter: a kind (`fills`) or a full topic name (`oms.fills`).
pub fn parse_topic_filter(value: &str, cfg: &KafkaConfig) -> Result<KafkaKind, String> {
    KafkaKind::parse(value)
        .or_else(|| kind_of(value, cfg))
        .ok_or_else(|| format!("unknown topic: {value}"))
}

// ---------- the I/O trait ----------

#[derive(Debug)]
pub struct RawMessage {
    pub partition: i32,
    pub offset: i64,
    pub timestamp_ms: Option<i64>,
    pub key: Option<Vec<u8>>,
    pub headers: Vec<(String, Vec<u8>)>,
    pub payload: Option<Vec<u8>>,
}

pub trait KafkaSource: Send {
    fn partitions(&self, topic: &str) -> Result<Vec<i32>, String>;
    /// `(low, high)`. `high` is the offset of the next message.
    fn watermarks(&self, topic: &str, partition: i32) -> Result<(i64, i64), String>;
    /// The first offset at or after the time. `None` when all messages are older.
    fn offset_for_time(&self, topic: &str, partition: i32, ms: i64) -> Result<Option<i64>, String>;
    /// `Err` when nothing could be read. A poll error after some messages
    /// came in is returned in `Chunk::error`, so those messages are kept.
    fn read(
        &self,
        topic: &str,
        partition: i32,
        from: i64,
        max: usize,
        deadline: Instant,
    ) -> Result<Chunk, String>;
}

/// Messages from one `read` call, and the error that stopped it, if any.
#[derive(Debug, Default)]
pub struct Chunk {
    pub messages: Vec<RawMessage>,
    pub error: Option<String>,
}

// ---------- decode ----------

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct KafkaHeader {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct KafkaMessage {
    pub topic: String,
    pub kind: KafkaKind,
    pub partition: i32,
    pub offset: i64,
    pub timestamp: Option<DateTime<Utc>>,
    pub key: Option<String>,
    pub headers: Vec<KafkaHeader>,
    pub payload: serde_json::Value,
    pub payload_is_text: bool,
    pub truncated: bool,
}

/// Cut a string to at most `max` bytes, on a character border.
fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

pub fn decode(topic: &str, kind: KafkaKind, raw: RawMessage) -> KafkaMessage {
    let key = raw.key.map(|k| String::from_utf8_lossy(&k).into_owned());
    let headers = raw
        .headers
        .into_iter()
        .map(|(key, value)| KafkaHeader {
            key,
            value: cut(&String::from_utf8_lossy(&value), MAX_HEADER),
        })
        .collect();

    let (payload, payload_is_text, truncated) = match raw.payload {
        None => (serde_json::Value::Null, false, false),
        // Too long: cut it and do not parse it.
        Some(bytes) if bytes.len() > MAX_PAYLOAD => {
            let text = cut(&String::from_utf8_lossy(&bytes), MAX_PAYLOAD);
            (serde_json::Value::String(text), true, true)
        }
        Some(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => (value, false, false),
            Err(_) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                (serde_json::Value::String(text), true, false)
            }
        },
    };

    KafkaMessage {
        topic: topic.to_string(),
        kind,
        partition: raw.partition,
        offset: raw.offset,
        timestamp: raw.timestamp_ms.and_then(DateTime::from_timestamp_millis),
        key,
        headers,
        payload,
        payload_is_text,
        truncated,
    }
}

// ---------- window ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub from: i64,
    pub count: usize,
    pub capped: bool,
}

/// Which offsets to read in one partition.
/// `since_offset`: outer `None` means no `since` filter. `Some(None)` means
/// `since` was given and no message is at or after it.
pub fn plan_window(low: i64, high: i64, per_partition: usize, since_offset: Option<Option<i64>>) -> Window {
    let empty = Window { from: high, count: 0, capped: false };
    if low >= high {
        return empty;
    }
    let newest = high - per_partition as i64;
    let (from, capped) = match since_offset {
        None => (low.max(newest), false),
        Some(None) => return empty,
        Some(Some(o)) => {
            let from = o.max(low);
            if high - from > per_partition as i64 {
                (newest, true)
            } else {
                (from, false)
            }
        }
    };
    Window { from, count: (high - from).max(0) as usize, capped }
}

// ---------- filter and merge ----------

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub kind: Option<KafkaKind>,
    pub key: Option<String>,
    pub q: Option<String>,
    pub since: Option<DateTime<Utc>>,
}

fn contains_ci(text: &str, needle_lower: &str) -> bool {
    text.to_lowercase().contains(needle_lower)
}

fn payload_text(payload: &serde_json::Value) -> String {
    match payload {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Filter {
    /// Lower-case `q` once. `matches` and `matches_pending` expect this.
    /// `read_window` does it itself.
    pub fn lowered(mut self) -> Filter {
        self.q = self.q.map(|q| q.to_lowercase());
        self
    }

    pub fn matches(&self, m: &KafkaMessage) -> bool {
        if self.kind.is_some_and(|k| k != m.kind) {
            return false;
        }
        if self.key.as_ref().is_some_and(|k| m.key.as_ref() != Some(k)) {
            return false;
        }
        if let Some(since) = self.since {
            if m.timestamp.is_none_or(|t| t < since) {
                return false;
            }
        }
        if let Some(q) = &self.q {
            let found = contains_ci(&payload_text(&m.payload), q)
                || m.key.as_deref().is_some_and(|k| contains_ci(k, q))
                || m.headers.iter().any(|h| contains_ci(&h.value, q));
            if !found {
                return false;
            }
        }
        true
    }

    /// Unsent rows have no Kafka time, so `since` is ignored.
    pub fn matches_pending(&self, p: &KafkaPending) -> bool {
        if self.kind.is_some_and(|k| k != p.kind) {
            return false;
        }
        if self.key.as_ref().is_some_and(|k| *k != p.key) {
            return false;
        }
        if let Some(q) = &self.q {
            if !contains_ci(&payload_text(&p.payload), q) && !contains_ci(&p.key, q) {
                return false;
            }
        }
        true
    }
}

/// Newest first. Equal times: topic, partition, then offset (newest first).
/// A message with no time sorts last.
pub fn merge(mut rows: Vec<KafkaMessage>, limit: usize) -> Vec<KafkaMessage> {
    rows.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| a.topic.cmp(&b.topic))
            .then_with(|| a.partition.cmp(&b.partition))
            .then_with(|| b.offset.cmp(&a.offset))
    });
    rows.truncate(limit);
    rows
}

// ---------- read a window of all topics ----------

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct KafkaTopicError {
    pub topic: String,
    pub error: String,
}

pub struct Read {
    pub messages: Vec<KafkaMessage>,
    pub errors: Vec<KafkaTopicError>,
    pub window_capped: bool,
}

fn read_partition(
    source: &dyn KafkaSource,
    topic: &str,
    kind: KafkaKind,
    partition: i32,
    filter: &Filter,
    per_partition: usize,
    deadline: Instant,
) -> Result<(Vec<KafkaMessage>, bool, Option<String>), String> {
    let (low, high) = source.watermarks(topic, partition)?;
    let since_offset = match filter.since {
        Some(t) => Some(source.offset_for_time(topic, partition, t.timestamp_millis())?),
        None => None,
    };
    let window = plan_window(low, high, per_partition, since_offset);
    if window.count == 0 {
        return Ok((Vec::new(), window.capped, None));
    }
    let chunk = source.read(topic, partition, window.from, window.count, deadline)?;
    let rows = chunk
        .messages
        .into_iter()
        .map(|r| decode(topic, kind, r))
        .filter(|m| filter.matches(m))
        .collect();
    Ok((rows, window.capped, chunk.error))
}

pub fn read_window(
    source: &dyn KafkaSource,
    cfg: &KafkaConfig,
    filter: &Filter,
    per_partition: usize,
    limit: usize,
    deadline: Instant,
) -> Read {
    let filter = &filter.clone().lowered();
    let per_partition = per_partition.min(MAX_PER_PARTITION);
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    let mut capped = false;
    let mut out_of_time = false;

    'kinds: for kind in ALL_KINDS {
        if filter.kind.is_some_and(|k| k != kind) {
            continue;
        }
        let topic = topic_for(kind, cfg);
        let partitions = match source.partitions(topic) {
            Ok(p) => p,
            Err(error) => {
                errors.push(KafkaTopicError { topic: topic.to_string(), error });
                continue;
            }
        };
        for partition in partitions {
            if Instant::now() >= deadline {
                out_of_time = true;
                break 'kinds;
            }
            match read_partition(source, topic, kind, partition, filter, per_partition, deadline) {
                Ok((found, was_capped, read_error)) => {
                    rows.extend(found);
                    capped |= was_capped;
                    // Messages read before the error stay in the result.
                    if let Some(error) = read_error {
                        errors.push(KafkaTopicError { topic: topic.to_string(), error });
                        break;
                    }
                }
                Err(error) => {
                    errors.push(KafkaTopicError { topic: topic.to_string(), error });
                    // The other partitions of this topic likely fail the same way.
                    break;
                }
            }
        }
    }
    if out_of_time {
        errors.push(KafkaTopicError { topic: String::new(), error: "deadline reached".to_string() });
    }
    Read { messages: merge(rows, limit.min(MAX_LIMIT)), errors, window_capped: capped }
}

// ---------- endpoint info ----------

#[derive(Debug, Clone, Serialize)]
pub struct EndpointInfo {
    pub brokers: Vec<String>,
    pub client_id: String,
    pub security: &'static str,
    pub topics: Vec<(KafkaKind, String)>,
}

/// The producer has no TLS or SASL setting, so the link is plain text.
pub fn security_of(_cfg: &KafkaConfig) -> &'static str {
    "plaintext"
}

/// Split on commas, trim, drop empty items, and drop anything up to the last `@`.
pub fn clean_brokers(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(|b| b.rsplit('@').next().unwrap_or(b).to_string())
        .filter(|b| !b.is_empty())
        .collect()
}

pub fn endpoint_info(cfg: &KafkaConfig) -> EndpointInfo {
    EndpointInfo {
        brokers: clean_brokers(&cfg.brokers),
        client_id: cfg.client_id.clone(),
        security: security_of(cfg),
        topics: ALL_KINDS.into_iter().map(|k| (k, topic_for(k, cfg).to_string())).collect(),
    }
}

// ---------- pending (unsent) rows ----------

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct KafkaPending {
    pub topic: String,
    pub kind: KafkaKind,
    pub key: String,
    pub payload: serde_json::Value,
    pub queued_since: Option<DateTime<Utc>>,
    pub truncated: bool,
}

/// An outbox record has no time of its own, so `queued_since` stays empty here.
pub fn pending_from(records: Vec<OutboxRecord>, cfg: &KafkaConfig) -> Vec<KafkaPending> {
    records
        .into_iter()
        .filter_map(|r| {
            let kind = kind_of(&r.topic, cfg)?;
            // Too long: cut it and do not parse it, like a decoded message.
            let (payload, truncated) = if r.payload.len() > MAX_PAYLOAD {
                (serde_json::Value::String(cut(&r.payload, MAX_PAYLOAD)), true)
            } else {
                let value = serde_json::from_str(&r.payload).unwrap_or(serde_json::Value::String(r.payload));
                (value, false)
            };
            Some(KafkaPending { topic: r.topic, kind, key: r.key, payload, queued_since: None, truncated })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    fn cfg() -> KafkaConfig {
        KafkaConfig {
            brokers: "host:9092".into(),
            client_id: "oms".into(),
            orders_topic: "oms.orders".into(),
            fills_topic: "oms.fills".into(),
            positions_topic: "oms.positions".into(),
            alerts_topic: "oms.alerts".into(),
        }
    }

    fn future() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn raw(partition: i32, offset: i64, ts: Option<i64>, payload: &str) -> RawMessage {
        RawMessage {
            partition,
            offset,
            timestamp_ms: ts,
            key: None,
            headers: vec![],
            payload: Some(payload.as_bytes().to_vec()),
        }
    }

    fn msg(topic: &str, partition: i32, offset: i64, ts: Option<i64>) -> KafkaMessage {
        decode(topic, KafkaKind::Orders, raw(partition, offset, ts, "{}"))
    }

    // low, high and the messages of one partition
    type Part = (i64, i64, Vec<RawMessage>);

    #[derive(Default)]
    struct FakeSource {
        data: HashMap<(String, i32), Part>,
        fail_topic: Option<String>,
    fail_read_topic: Option<String>,
    poll_error_topic: Option<String>,
        reads: Mutex<Vec<String>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeSource {
        fn with(mut self, topic: &str, partition: i32, low: i64, high: i64, msgs: Vec<RawMessage>) -> Self {
            self.data.insert((topic.to_string(), partition), (low, high, msgs));
            self
        }
    }

    impl KafkaSource for FakeSource {
        fn partitions(&self, topic: &str) -> Result<Vec<i32>, String> {
            self.calls.lock().unwrap().push(topic.to_string());
            if self.fail_topic.as_deref() == Some(topic) {
                return Err("boom".into());
            }
            let mut p: Vec<i32> = self.data.keys().filter(|(t, _)| t == topic).map(|(_, p)| *p).collect();
            p.sort();
            Ok(p)
        }
        fn watermarks(&self, topic: &str, partition: i32) -> Result<(i64, i64), String> {
            let (low, high, _) = &self.data[&(topic.to_string(), partition)];
            Ok((*low, *high))
        }
        fn offset_for_time(&self, topic: &str, partition: i32, ms: i64) -> Result<Option<i64>, String> {
            let (_, _, msgs) = &self.data[&(topic.to_string(), partition)];
            Ok(msgs.iter().find(|m| m.timestamp_ms.is_some_and(|t| t >= ms)).map(|m| m.offset))
        }
        fn read(&self, topic: &str, partition: i32, from: i64, max: usize, _d: Instant) -> Result<Chunk, String> {
            self.reads.lock().unwrap().push(topic.to_string());
            if self.fail_read_topic.as_deref() == Some(topic) {
                return Err("read failed".into());
            }
            let (_, _, msgs) = &self.data[&(topic.to_string(), partition)];
            let messages = msgs
                .iter()
                .filter(|m| m.offset >= from)
                .take(max)
                .map(|m| RawMessage {
                    partition: m.partition,
                    offset: m.offset,
                    timestamp_ms: m.timestamp_ms,
                    key: m.key.clone(),
                    headers: m.headers.clone(),
                    payload: m.payload.clone(),
                })
                .collect();
            let error = (self.poll_error_topic.as_deref() == Some(topic)).then(|| "poll failed".to_string());
            Ok(Chunk { messages, error })
        }
    }

    // ----- window -----

    #[test]
    fn window_reads_the_newest_n() {
        let w = plan_window(0, 1000, 200, None);
        assert_eq!((w.from, w.count, w.capped), (800, 200, false));
    }

    #[test]
    fn window_never_starts_below_low() {
        let w = plan_window(950, 1000, 200, None);
        assert_eq!((w.from, w.count), (950, 50));
    }

    #[test]
    fn window_is_empty_when_low_equals_high() {
        assert_eq!(plan_window(5, 5, 200, None).count, 0);
    }

    #[test]
    fn window_since_starts_at_the_offset_and_caps() {
        let w = plan_window(0, 1000, 200, Some(Some(100)));
        assert_eq!((w.from, w.count, w.capped), (800, 200, true));
        let w = plan_window(0, 1000, 200, Some(Some(900)));
        assert_eq!((w.from, w.count, w.capped), (900, 100, false));
    }

    #[test]
    fn window_since_with_no_match_is_empty() {
        assert_eq!(plan_window(0, 1000, 200, Some(None)).count, 0);
    }

    #[test]
    fn window_since_below_low_starts_at_low() {
        let w = plan_window(950, 1000, 200, Some(Some(10)));
        assert_eq!((w.from, w.count), (950, 50));
    }

    // ----- decode -----

    fn decoded(payload: Option<Vec<u8>>) -> KafkaMessage {
        let mut r = raw(0, 0, None, "");
        r.payload = payload;
        decode("t", KafkaKind::Orders, r)
    }

    #[test]
    fn payload_json_is_parsed() {
        let m = decoded(Some(br#"{"a":1}"#.to_vec()));
        assert_eq!(m.payload, serde_json::json!({"a": 1}));
        assert!(!m.payload_is_text);
    }

    #[test]
    fn payload_text_is_kept_as_text() {
        let m = decoded(Some(b"hello".to_vec()));
        assert_eq!(m.payload, serde_json::json!("hello"));
        assert!(m.payload_is_text);
    }

    #[test]
    fn payload_invalid_utf8_is_lossy() {
        let m = decoded(Some(vec![b'a', 0xff, b'b']));
        assert_eq!(m.payload, serde_json::json!("a\u{fffd}b"));
        assert!(m.payload_is_text);
    }

    #[test]
    fn payload_over_the_cap_is_cut_and_not_parsed() {
        // Valid JSON, too long. Two-byte characters: the cut falls inside one.
        let body = "é".repeat(MAX_PAYLOAD);
        let m = decoded(Some(format!("\"{body}\"").into_bytes()));
        assert!(m.truncated);
        let text = m.payload.as_str().unwrap();
        assert!(text.len() <= MAX_PAYLOAD);
        assert!(text.starts_with('"'));
        // Three-byte characters at the border must not panic either.
        let odd = format!("a{}", "€".repeat(MAX_PAYLOAD));
        let m = decoded(Some(odd.into_bytes()));
        assert!(m.truncated && m.payload.as_str().unwrap().len() <= MAX_PAYLOAD);
    }

    #[test]
    fn payload_none_is_null() {
        let m = decoded(None);
        assert!(m.payload.is_null() && !m.truncated && !m.payload_is_text);
    }

    #[test]
    fn header_value_is_cut() {
        let mut r = raw(0, 0, None, "{}");
        r.headers = vec![("h".into(), "x".repeat(MAX_HEADER + 50).into_bytes())];
        let m = decode("t", KafkaKind::Orders, r);
        assert_eq!(m.headers[0].value.len(), MAX_HEADER);
    }

    // ----- merge -----

    #[test]
    fn merge_orders_newest_first_with_a_total_order() {
        let rows = vec![
            msg("b", 0, 1, Some(100)),
            msg("a", 1, 5, Some(100)),
            msg("a", 0, 2, Some(100)),
            msg("a", 0, 3, Some(100)),
            msg("z", 0, 0, Some(200)),
        ];
        let got: Vec<(String, i32, i64)> =
            merge(rows, 10).into_iter().map(|m| (m.topic, m.partition, m.offset)).collect();
        assert_eq!(
            got,
            vec![
                ("z".into(), 0, 0),
                ("a".into(), 0, 3),
                ("a".into(), 0, 2),
                ("a".into(), 1, 5),
                ("b".into(), 0, 1)
            ]
        );
    }

    #[test]
    fn merge_puts_missing_timestamps_last() {
        let got = merge(vec![msg("a", 0, 9, None), msg("a", 0, 1, Some(1))], 10);
        assert_eq!(got[0].offset, 1);
        assert_eq!(got[1].offset, 9);
    }

    #[test]
    fn merge_applies_the_limit() {
        let rows = (0..10).map(|i| msg("a", 0, i, Some(i))).collect();
        let got = merge(rows, 3);
        assert_eq!(got.iter().map(|m| m.offset).collect::<Vec<_>>(), vec![9, 8, 7]);
    }

    #[test]
    fn filters_run_before_the_limit() {
        let msgs: Vec<RawMessage> = (0..500)
            .map(|i| raw(0, i, Some(i), if i == 0 { r#"{"hit":"needle"}"# } else { r#"{"hit":"no"}"# }))
            .collect();
        let src = FakeSource::default().with("oms.orders", 0, 0, 500, msgs);
        let f = Filter { q: Some("NEEDLE".into()), ..Default::default() };
        let r = read_window(&src, &cfg(), &f, 1000, 5, future());
        assert_eq!(r.messages.len(), 1);
        assert_eq!(r.messages[0].offset, 0);
    }

    // ----- filters -----

    #[test]
    fn filter_key_is_exact() {
        let mut m = msg("a", 0, 0, Some(1));
        m.key = Some("ord-1".into());
        let f = |k: &str| Filter { key: Some(k.into()), ..Default::default() };
        assert!(f("ord-1").matches(&m));
        assert!(!f("ord").matches(&m));
        assert!(!f("ORD-1").matches(&m));
    }

    #[test]
    fn filter_text_is_case_insensitive_and_covers_key_and_headers() {
        let mut m = msg("a", 0, 0, Some(1));
        m.payload = serde_json::json!({"sym": "AAPL"});
        m.key = Some("KeyOne".into());
        m.headers = vec![KafkaHeader { key: "h".into(), value: "HeaderVal".into() }];
        let q = |s: &str| Filter { q: Some(s.into()), ..Default::default() };
        assert!(q("aapl").matches(&m));
        assert!(q("keyone").matches(&m));
        assert!(q("headerval").matches(&m));
        assert!(!q("nope").matches(&m));
    }

    #[test]
    fn filter_since_drops_older_and_untimed_messages() {
        let since = DateTime::from_timestamp_millis(1000).unwrap();
        let f = Filter { since: Some(since), ..Default::default() };
        assert!(f.matches(&msg("a", 0, 0, Some(1000))));
        assert!(!f.matches(&msg("a", 0, 0, Some(999))));
        assert!(!f.matches(&msg("a", 0, 0, None)));
    }

    #[test]
    fn filter_pending_ignores_since() {
        let p = KafkaPending {
            topic: "oms.fills".into(),
            kind: KafkaKind::Fills,
            key: "k".into(),
            payload: serde_json::json!({"x": 1}),
            queued_since: None,
            truncated: false,
        };
        let f = Filter { since: Some(Utc::now()), key: Some("k".into()), ..Default::default() };
        assert!(f.matches_pending(&p));
        let f = Filter { kind: Some(KafkaKind::Orders), ..Default::default() };
        assert!(!f.matches_pending(&p));
        let f = Filter { q: Some("X".into()), ..Default::default() }.lowered();
        assert!(f.matches_pending(&p));
    }

    #[test]
    fn topic_filter_accepts_kind_or_full_name_and_rejects_others() {
        let c = cfg();
        assert_eq!(parse_topic_filter("fills", &c), Ok(KafkaKind::Fills));
        assert_eq!(parse_topic_filter("oms.alerts", &c), Ok(KafkaKind::Alerts));
        assert!(parse_topic_filter("other", &c).is_err());
    }

    // ----- read_window -----

    fn full_source() -> FakeSource {
        let mut s = FakeSource::default();
        for t in ["oms.orders", "oms.fills", "oms.positions", "oms.alerts"] {
            s = s.with(t, 0, 0, 1, vec![raw(0, 0, Some(1), "{}")]);
        }
        s
    }

    #[test]
    fn one_failing_topic_does_not_hide_the_others() {
        let mut src = full_source();
        src.fail_topic = Some("oms.fills".into());
        let r = read_window(&src, &cfg(), &Filter::default(), 10, 10, future());
        assert_eq!(r.messages.len(), 3);
        assert_eq!(r.errors, vec![KafkaTopicError { topic: "oms.fills".into(), error: "boom".into() }]);
    }

    #[test]
    fn a_kind_filter_reads_only_that_topic() {
        let src = full_source();
        let f = Filter { kind: Some(KafkaKind::Alerts), ..Default::default() };
        let r = read_window(&src, &cfg(), &f, 10, 10, future());
        assert_eq!(r.messages.len(), 1);
        assert_eq!(*src.calls.lock().unwrap(), vec!["oms.alerts".to_string()]);
    }

    #[test]
    fn slow_source_hits_the_deadline_and_returns() {
        let src = full_source();
        let past = Instant::now() - Duration::from_secs(1);
        let r = read_window(&src, &cfg(), &Filter::default(), 10, 10, past);
        assert!(src.reads.lock().unwrap().is_empty());
        assert_eq!(r.errors.iter().filter(|e| e.error == "deadline reached").count(), 1);
    }

    #[test]
    fn a_partition_read_error_is_reported_and_others_still_read() {
        let mut src = full_source();
        src.fail_read_topic = Some("oms.orders".into());
        let r = read_window(&src, &cfg(), &Filter::default(), 10, 10, future());
        assert_eq!(r.messages.len(), 3);
        assert_eq!(r.errors, vec![KafkaTopicError { topic: "oms.orders".into(), error: "read failed".into() }]);
    }

    #[test]
    fn a_poll_error_keeps_the_messages_already_read() {
        let mut src = full_source();
        src.poll_error_topic = Some("oms.orders".into());
        let r = read_window(&src, &cfg(), &Filter::default(), 10, 10, future());
        assert_eq!(r.messages.len(), 4);
        assert_eq!(r.errors, vec![KafkaTopicError { topic: "oms.orders".into(), error: "poll failed".into() }]);
    }

    #[test]
    fn since_drops_older_rows_and_flags_a_capped_window() {
        // 10 messages, time = offset * 10. Window of 4, since time 20 (offset 2).
        let msgs: Vec<RawMessage> = (0..10).map(|i| raw(0, i, Some(i * 10), "{}")).collect();
        let src = FakeSource::default().with("oms.orders", 0, 0, 10, msgs);
        let since = DateTime::from_timestamp_millis(20).unwrap();
        let f = Filter { since: Some(since), ..Default::default() };
        let r = read_window(&src, &cfg(), &f, 4, 100, future());
        assert!(r.window_capped);
        assert_eq!(r.messages.iter().map(|m| m.offset).collect::<Vec<_>>(), vec![9, 8, 7, 6]);
        // A wide window reaches the since offset: nothing older, no cap.
        let r = read_window(&src, &cfg(), &f, 100, 100, future());
        assert!(!r.window_capped);
        assert_eq!(r.messages.len(), 8);
        assert_eq!(r.messages.last().unwrap().offset, 2);
    }

    #[test]
    fn a_long_pending_payload_is_cut() {
        let big = format!("\"{}\"", "x".repeat(MAX_PAYLOAD + 10));
        let rec = OutboxRecord { topic: "oms.fills".into(), key: "o1".into(), payload: big };
        let got = pending_from(vec![rec], &cfg());
        assert!(got[0].truncated);
        assert!(got[0].payload.as_str().unwrap().len() <= MAX_PAYLOAD);
    }

    #[test]
    fn filter_lowered_lowercases_q_once() {
        let f = Filter { q: Some("AbC".into()), ..Default::default() }.lowered();
        assert_eq!(f.q.as_deref(), Some("abc"));
    }

    // ----- endpoint info -----

    #[test]
    fn endpoint_info_has_no_secrets() {
        let mut c = cfg();
        c.brokers = "user:pw@host:9092,host2:9093".into();
        let json = serde_json::to_string(&endpoint_info(&c)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        // Only these keys are exposed, so a new field must be added here on purpose.
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, vec!["brokers", "client_id", "security", "topics"]);
        assert_eq!(v["brokers"], serde_json::json!(["host:9092", "host2:9093"]));
    }

    #[test]
    fn brokers_drop_anything_before_an_at_sign() {
        assert_eq!(clean_brokers("a:b@c@host:1"), vec!["host:1"]);
    }

    #[test]
    fn brokers_split_trim_and_skip_empty() {
        assert_eq!(clean_brokers(" a:1 , ,b:2,"), vec!["a:1", "b:2"]);
    }

    #[test]
    fn security_is_plaintext_without_tls_or_sasl_config() {
        assert_eq!(security_of(&cfg()), "plaintext");
    }

    #[test]
    fn pending_records_map_to_kind_and_json() {
        let rec = OutboxRecord { topic: "oms.fills".into(), key: "o1".into(), payload: r#"{"q":2}"#.into() };
        let got = pending_from(vec![rec], &cfg());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, KafkaKind::Fills);
        assert_eq!(got[0].payload, serde_json::json!({"q": 2}));
    }
}
