//! Admin API: read the OMS Kafka topics and check the Kafka link.
//!
//! Both routes are read only. Kafka faults never turn into a 5xx: they come
//! back as `errors` (list) or `reachable: false` (endpoint).

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::warn;

use crate::app_state::{AppState, KafkaView};
use crate::kafka::KafkaConfig;
use crate::kafka_events::{
    endpoint_info, parse_topic_filter, pending_from, read_window, Filter, KafkaMessage,
    KafkaPending, KafkaSource, KafkaTopicError, DEFAULT_PER_PARTITION, MAX_LIMIT,
    MAX_PER_PARTITION,
};
use crate::kafka_outbox as outbox;
use crate::kafka_reader::RdKafkaSource;

const DEFAULT_LIMIT: usize = 200;
/// Rows read from each outbox table.
const PENDING_BATCH: i64 = 100;
/// The whole request, including a stuck Kafka call.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
/// The read stops here, so a slow read still returns what it has.
const READ_DEADLINE: Duration = Duration::from_secs(4);
const NOT_CONFIGURED: &str = "KAFKA_BROKER is not set";
/// Kafka reads that may run at once, for the list and the endpoint together.
const MAX_KAFKA_READS: usize = 2;
const BUSY: &str = "busy, try again";

/// The shared limit on concurrent Kafka reads.
fn kafka_permits() -> &'static Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(Semaphore::new(MAX_KAFKA_READS)))
}

// ---------- query ----------

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct KafkaEventsQuery {
    /// A kind (`orders`, `fills`, `positions`, `alerts`) or a configured topic name.
    pub topic: Option<String>,
    /// Exact message key.
    pub key: Option<String>,
    /// Text to find in the payload, key or headers (case does not matter).
    pub q: Option<String>,
    /// Only messages at or after this time (RFC 3339).
    pub since: Option<String>,
    /// Rows to return, newest first. Default 200, at most 1000.
    pub limit: Option<i64>,
    /// Messages read from each partition. Default 200, at most 1000.
    pub per_partition: Option<i64>,
}

fn non_blank(v: &Option<String>) -> Option<String> {
    v.as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The filter, the row limit and the per-partition limit. `Err` is a 400 text.
pub fn parse_query(
    q: &KafkaEventsQuery,
    cfg: &KafkaConfig,
) -> Result<(Filter, usize, usize), String> {
    let limit = match q.limit {
        None => DEFAULT_LIMIT,
        Some(n) if n < 1 => return Err("limit must be at least 1".to_string()),
        Some(n) => (n as usize).min(MAX_LIMIT),
    };
    let per_partition = match q.per_partition {
        None => DEFAULT_PER_PARTITION,
        Some(n) if n < 1 => return Err("per_partition must be at least 1".to_string()),
        Some(n) => (n as usize).min(MAX_PER_PARTITION),
    };
    let since = match non_blank(&q.since) {
        None => None,
        Some(text) => Some(
            DateTime::parse_from_rfc3339(&text)
                .map_err(|_| format!("since is not an RFC 3339 time: {text}"))?
                .with_timezone(&Utc),
        ),
    };
    let kind = match non_blank(&q.topic) {
        None => None,
        Some(t) => Some(parse_topic_filter(&t, cfg)?),
    };
    let filter = Filter {
        kind,
        key: non_blank(&q.key),
        q: non_blank(&q.q),
        since,
    }
    .lowered();
    Ok((filter, limit, per_partition))
}

// ---------- helpers ----------

/// Run blocking code on the blocking pool. A timeout or a panic is an error text.
/// A timed out call keeps its thread until its own calls end; each has a time limit.
pub async fn run_blocking<T, F>(f: F, limit: Duration) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(f)).await {
        Err(_) => Err(format!("timed out after {} ms", limit.as_millis())),
        Ok(Err(e)) => Err(format!("read task failed: {e}")),
        Ok(Ok(v)) => Ok(v),
    }
}

/// `run_blocking` behind a permit. The permit moves into the thread, so it is
/// freed when the blocking work ends, not at the timeout. No permit: `BUSY`.
async fn run_limited<T, F>(permits: &Arc<Semaphore>, f: F, limit: Duration) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let permit = permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| BUSY.to_string())?;
    run_blocking(
        move || {
            let _permit = permit;
            f()
        },
        limit,
    )
    .await
}

/// Take `user:pw@` out of any broker text a Kafka error repeats.
fn scrub(text: &str, cfg: &KafkaConfig) -> String {
    let mut out = text.to_string();
    for broker in cfg.brokers.split(',').map(str::trim) {
        if let Some((secret, _)) = broker.rsplit_once('@') {
            if !secret.is_empty() {
                out = out.replace(&format!("{secret}@"), "");
            }
        }
    }
    out
}

/// Topic names used when Kafka is off, so unsent rows still sort into kinds.
fn default_config() -> KafkaConfig {
    KafkaConfig {
        brokers: String::new(),
        client_id: String::new(),
        orders_topic: "oms.orders".to_string(),
        fills_topic: "oms.fills".to_string(),
        positions_topic: "oms.positions".to_string(),
        alerts_topic: "oms.alerts".to_string(),
    }
}

type Connect = dyn Fn(&KafkaConfig) -> Result<Box<dyn KafkaSource>, String> + Send + Sync;

fn real_connect(cfg: &KafkaConfig) -> Result<Box<dyn KafkaSource>, String> {
    RdKafkaSource::connect(cfg).map(|s| Box::new(s) as Box<dyn KafkaSource>)
}

// ---------- list ----------

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct KafkaEventsResponse {
    /// False when KAFKA_BROKER is not set. Then `messages` is empty.
    pub configured: bool,
    /// Why Kafka is off. Null when configured.
    pub reason: Option<String>,
    pub generated_at: DateTime<Utc>,
    /// Newest first.
    pub messages: Vec<KafkaMessage>,
    /// Events saved in the outbox and not sent yet (filtered, at most `limit`).
    pub pending: Vec<KafkaPending>,
    /// All unsent events, before any filter.
    pub pending_total: i64,
    /// A partition had more messages than `per_partition`, so older ones were not read.
    pub window_capped: bool,
    /// Faults that left part of the result out. The request still succeeds.
    pub errors: Vec<KafkaTopicError>,
}

/// The unsent rows (up to 100 from each table) as pending entries.
async fn fetch_pending(
    pool: &PgPool,
    cfg: &KafkaConfig,
    errors: &mut Vec<KafkaTopicError>,
) -> Vec<KafkaPending> {
    let topics = cfg.topics();
    let mut records = Vec::new();
    match outbox::fetch_batch(pool, PENDING_BATCH).await {
        Ok(rows) => records.extend(rows.iter().flat_map(|r| outbox::records_for(r, &topics))),
        Err(e) => errors.push(outbox_error("order events", &e)),
    }
    match outbox::fetch_position_batch(pool, PENDING_BATCH).await {
        Ok(rows) => records.extend(
            rows.iter()
                .filter_map(|r| outbox::position_record(r, &topics)),
        ),
        Err(e) => errors.push(outbox_error("positions", &e)),
    }
    match outbox::fetch_alert_batch(pool, PENDING_BATCH).await {
        Ok(rows) => records.extend(rows.iter().map(|r| outbox::alert_record(r, &topics))),
        Err(e) => errors.push(outbox_error("alerts", &e)),
    }
    pending_from(records, cfg)
}

fn outbox_error(what: &str, e: &sqlx::Error) -> KafkaTopicError {
    warn!(error = %e, "kafka events: cannot read unsent {what}");
    KafkaTopicError {
        topic: "outbox".to_string(),
        error: format!("cannot read unsent {what}"),
    }
}

/// The list, with the Kafka connection and the clock passed in so tests can fake both.
async fn build_list(
    view: Option<&KafkaView>,
    pool: &PgPool,
    connect: Arc<Connect>,
    permits: &Arc<Semaphore>,
    q: &KafkaEventsQuery,
) -> Result<KafkaEventsResponse, String> {
    let cfg = view
        .map(|v| v.config.clone())
        .unwrap_or_else(default_config);
    let (filter, limit, per_partition) = parse_query(q, &cfg)?;

    let mut errors = Vec::new();
    let mut messages = Vec::new();
    let mut window_capped = false;
    if let Some(view) = view {
        let (c, f) = (view.config.clone(), filter.clone());
        let ran = run_limited(
            permits,
            move || {
                let source = connect(&c)?;
                Ok::<_, String>(read_window(
                    &*source,
                    &c,
                    &f,
                    per_partition,
                    limit,
                    Instant::now() + READ_DEADLINE,
                ))
            },
            TOTAL_TIMEOUT,
        )
        .await
        .and_then(|r| r);
        match ran {
            Ok(read) => {
                messages = read.messages;
                window_capped = read.window_capped;
                errors = read.errors;
            }
            Err(error) => errors.push(KafkaTopicError {
                topic: String::new(),
                error,
            }),
        }
        for e in &mut errors {
            e.error = scrub(&e.error, &view.config);
        }
        if !errors.is_empty() {
            warn!(count = errors.len(), "kafka events: read had errors");
        }
    }

    let all_pending = fetch_pending(pool, &cfg, &mut errors).await;
    let pending_total = match outbox::pending_count(pool).await {
        Ok(n) => n,
        Err(e) => {
            // The fallback is a lower bound (at most 300), so say so.
            errors.push(outbox_error("count", &e));
            all_pending.len() as i64
        }
    };
    let pending = all_pending
        .into_iter()
        .filter(|p| filter.matches_pending(p))
        .take(limit)
        .collect();

    Ok(KafkaEventsResponse {
        configured: view.is_some(),
        reason: view.is_none().then(|| NOT_CONFIGURED.to_string()),
        generated_at: Utc::now(),
        messages,
        pending,
        pending_total,
        window_capped,
        errors,
    })
}

/// List the newest messages on the OMS Kafka topics
#[utoipa::path(
    get, path = "/admin/events/kafka", tag = "admin",
    operation_id = "list_kafka_events",
    params(KafkaEventsQuery),
    responses(
        (status = 200, description = "Messages, newest first, and the unsent outbox rows. Kafka faults are in `errors`.", body = KafkaEventsResponse),
        (status = 400, description = "A query value is not valid"),
    ),
    security(("bearer_token" = []))
)]
pub async fn list_kafka_events(
    State(state): State<AppState>,
    Query(q): Query<KafkaEventsQuery>,
) -> Response {
    match build_list(
        state.kafka(),
        state.pool(),
        Arc::new(real_connect),
        kafka_permits(),
        &q,
    )
    .await
    {
        Ok(body) => Json(body).into_response(),
        Err(text) => (StatusCode::BAD_REQUEST, text).into_response(),
    }
}

// ---------- endpoint ----------

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PartitionMarks {
    pub partition: i32,
    /// First offset still on the broker.
    pub low: i64,
    /// Offset of the next message.
    pub high: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct TopicHealth {
    /// `orders`, `fills`, `positions` or `alerts`.
    pub kind: String,
    pub topic: String,
    pub partitions: Vec<PartitionMarks>,
    /// Why this topic could not be read.
    pub error: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OutboxHealth {
    /// Unsent events. Null when the count failed.
    pub pending: Option<i64>,
    pub last_send_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_error_at: Option<DateTime<Utc>>,
    pub published_total: u64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct EndpointResponse {
    pub configured: bool,
    /// Why Kafka is off. Absent when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Broker list without credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brokers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// "plaintext": the OMS has no TLS or SASL setting for Kafka.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<TopicHealth>>,
    /// True only if every metadata and watermark call worked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reachable: Option<bool>,
    /// The first fault, when `reachable` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub checked_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbox: Option<OutboxHealth>,
}

fn topic_health(
    source: &dyn KafkaSource,
    kind: &str,
    topic: &str,
    deadline: Instant,
) -> TopicHealth {
    let mut health = TopicHealth {
        kind: kind.to_string(),
        topic: topic.to_string(),
        partitions: Vec::new(),
        error: None,
    };
    let ids = match source.partitions(topic) {
        Ok(ids) => ids,
        Err(e) => {
            health.error = Some(e);
            return health;
        }
    };
    for partition in ids {
        if Instant::now() >= deadline {
            health.error = Some("deadline reached".to_string());
            break;
        }
        match source.watermarks(topic, partition) {
            Ok((low, high)) => health.partitions.push(PartitionMarks {
                partition,
                low,
                high,
            }),
            Err(e) => {
                health.error = Some(format!("partition {partition}: {e}"));
                break;
            }
        }
    }
    health
}

/// The endpoint report. `source` is `Err` when no connection could be made.
pub fn endpoint_response(
    view: Option<&KafkaView>,
    source: Result<&dyn KafkaSource, String>,
    pending: Option<i64>,
    now: DateTime<Utc>,
    deadline: Instant,
) -> EndpointResponse {
    let Some(view) = view else {
        return EndpointResponse {
            configured: false,
            reason: Some(NOT_CONFIGURED.to_string()),
            brokers: None,
            client_id: None,
            security: None,
            topics: None,
            reachable: None,
            error: None,
            checked_at: now,
            outbox: None,
        };
    };
    let info = endpoint_info(&view.config);
    let (topics, error) = match source {
        Err(e) => (
            info.topics
                .iter()
                .map(|(k, t)| TopicHealth {
                    kind: k.as_str().into(),
                    topic: t.clone(),
                    partitions: vec![],
                    error: None,
                })
                .collect(),
            Some(e),
        ),
        Ok(source) => {
            let topics: Vec<TopicHealth> = info
                .topics
                .iter()
                .map(|(k, t)| topic_health(source, k.as_str(), t, deadline))
                .collect();
            let error = topics
                .iter()
                .find_map(|t| t.error.as_ref().map(|e| format!("{}: {e}", t.topic)));
            (topics, error)
        }
    };
    let snap = view.status.snapshot();
    EndpointResponse {
        configured: true,
        reason: None,
        brokers: Some(info.brokers),
        client_id: Some(info.client_id),
        security: Some(info.security.to_string()),
        topics: Some(topics),
        reachable: Some(error.is_none()),
        error: error.map(|e| scrub(&e, &view.config)),
        checked_at: now,
        outbox: Some(OutboxHealth {
            pending,
            last_send_at: snap.last_send_at,
            last_error: snap.last_error.map(|e| scrub(&e, &view.config)),
            last_error_at: snap.last_error_at,
            published_total: snap.published_total,
        }),
    }
}

async fn build_endpoint(
    view: Option<&KafkaView>,
    pool: &PgPool,
    connect: Arc<Connect>,
    permits: &Arc<Semaphore>,
) -> EndpointResponse {
    let Some(view) = view else {
        return endpoint_response(None, Err(String::new()), None, Utc::now(), Instant::now());
    };
    let pending = outbox::pending_count(pool).await.ok();
    let v = view.clone();
    let ran = run_limited(
        permits,
        move || {
            let source = connect(&v.config)?;
            Ok::<_, String>(endpoint_response(
                Some(&v),
                Ok(&*source),
                pending,
                Utc::now(),
                Instant::now() + READ_DEADLINE,
            ))
        },
        TOTAL_TIMEOUT,
    )
    .await
    .and_then(|r| r);
    match ran {
        Ok(body) => body,
        Err(e) => endpoint_response(Some(view), Err(e), pending, Utc::now(), Instant::now()),
    }
}

/// Check the link to Kafka: topics, partitions and offsets
#[utoipa::path(
    get, path = "/admin/events/kafka/endpoint", tag = "admin",
    operation_id = "kafka_endpoint",
    responses((status = 200, description = "Always 200. A Kafka fault shows as `reachable: false`.", body = EndpointResponse)),
    security(("bearer_token" = []))
)]
pub async fn kafka_endpoint(State(state): State<AppState>) -> Json<EndpointResponse> {
    let body = build_endpoint(
        state.kafka(),
        state.pool(),
        Arc::new(real_connect),
        kafka_permits(),
    )
    .await;
    if body.reachable == Some(false) {
        warn!("kafka endpoint check: not reachable");
    }
    Json(body)
}

pub fn admin_routes() -> axum::Router<AppState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/admin/events/kafka", get(list_kafka_events))
        .route("/admin/events/kafka/endpoint", get(kafka_endpoint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kafka_events::{Chunk, RawMessage};
    use crate::kafka_outbox::OutboxRecord;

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

    fn view(c: KafkaConfig) -> KafkaView {
        KafkaView {
            config: c,
            status: Default::default(),
        }
    }

    /// One partition per topic with watermarks (0, 5) and one message.
    /// `fail_marks` makes the watermark call fail for that topic.
    struct Fake {
        fail_marks: Option<String>,
    }

    impl KafkaSource for Fake {
        fn partitions(&self, _topic: &str) -> Result<Vec<i32>, String> {
            Ok(vec![0])
        }
        fn watermarks(&self, topic: &str, _p: i32) -> Result<(i64, i64), String> {
            if self.fail_marks.as_deref() == Some(topic) {
                return Err("marks failed".into());
            }
            Ok((0, 5))
        }
        fn offset_for_time(&self, _t: &str, _p: i32, _ms: i64) -> Result<Option<i64>, String> {
            Ok(Some(0))
        }
        fn read(
            &self,
            _t: &str,
            _p: i32,
            from: i64,
            _max: usize,
            _d: Instant,
        ) -> Result<Chunk, String> {
            let m = RawMessage {
                partition: 0,
                offset: from,
                timestamp_ms: Some(1_000),
                key: Some(b"k".to_vec()),
                headers: vec![],
                payload: Some(b"{}".to_vec()),
            };
            Ok(Chunk {
                messages: vec![m],
                error: None,
            })
        }
    }

    fn permits(n: usize) -> Arc<Semaphore> {
        Arc::new(Semaphore::new(n))
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn q() -> KafkaEventsQuery {
        KafkaEventsQuery::default()
    }

    // ----- query -----

    #[test]
    fn query_defaults_and_caps() {
        let (f, limit, per) = parse_query(&q(), &cfg()).unwrap();
        assert_eq!((limit, per), (200, 200));
        assert!(f.kind.is_none() && f.since.is_none());
        let big = KafkaEventsQuery {
            limit: Some(5000),
            per_partition: Some(9999),
            ..q()
        };
        let (_, limit, per) = parse_query(&big, &cfg()).unwrap();
        assert_eq!((limit, per), (1000, 1000));
        assert!(parse_query(
            &KafkaEventsQuery {
                limit: Some(0),
                ..q()
            },
            &cfg()
        )
        .is_err());
        assert!(parse_query(
            &KafkaEventsQuery {
                per_partition: Some(0),
                ..q()
            },
            &cfg()
        )
        .is_err());
        // Blank text means no filter.
        let blank = KafkaEventsQuery {
            topic: Some("".into()),
            key: Some(" ".into()),
            ..q()
        };
        assert!(parse_query(&blank, &cfg()).unwrap().0.key.is_none());
    }

    #[test]
    fn query_rejects_a_bad_since_and_an_unknown_topic() {
        let bad = KafkaEventsQuery {
            since: Some("yesterday".into()),
            ..q()
        };
        assert!(parse_query(&bad, &cfg()).unwrap_err().contains("since"));
        let ok = KafkaEventsQuery {
            since: Some("2026-12-09T10:00:00Z".into()),
            ..q()
        };
        assert!(parse_query(&ok, &cfg()).unwrap().0.since.is_some());
        let unknown = KafkaEventsQuery {
            topic: Some("other.topic".into()),
            ..q()
        };
        assert!(parse_query(&unknown, &cfg())
            .unwrap_err()
            .contains("unknown topic"));
        let by_name = KafkaEventsQuery {
            topic: Some("oms.fills".into()),
            ..q()
        };
        assert!(parse_query(&by_name, &cfg()).unwrap().0.kind.is_some());
    }

    // ----- endpoint -----

    #[test]
    fn endpoint_response_lists_topics_with_watermarks() {
        let v = view(cfg());
        let r = endpoint_response(
            Some(&v),
            Ok(&Fake { fail_marks: None }),
            Some(3),
            Utc::now(),
            far(),
        );
        assert_eq!(r.reachable, Some(true));
        assert!(r.error.is_none());
        let topics = r.topics.unwrap();
        assert_eq!(topics.len(), 4);
        assert_eq!(topics[0].topic, "oms.orders");
        assert_eq!(
            (topics[0].partitions[0].low, topics[0].partitions[0].high),
            (0, 5)
        );
        assert_eq!(r.outbox.unwrap().pending, Some(3));
    }

    #[test]
    fn endpoint_response_is_reachable_only_when_every_call_works() {
        let v = view(cfg());
        let r = endpoint_response(
            Some(&v),
            Ok(&Fake {
                fail_marks: Some("oms.fills".into()),
            }),
            None,
            Utc::now(),
            far(),
        );
        assert_eq!(r.reachable, Some(false));
        assert!(r.error.unwrap().contains("oms.fills"));
        assert!(r.outbox.unwrap().pending.is_none());
        let r = endpoint_response(
            Some(&v),
            Err("no connection".into()),
            None,
            Utc::now(),
            far(),
        );
        assert_eq!(
            (r.reachable, r.error.as_deref()),
            (Some(false), Some("no connection"))
        );
    }

    #[test]
    fn endpoint_response_has_no_secrets() {
        let mut c = cfg();
        c.brokers = "user:pw@host:9092".into();
        let v = view(c);
        let r = endpoint_response(
            Some(&v),
            Err("cannot resolve user:pw@host:9092".into()),
            None,
            Utc::now(),
            far(),
        );
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("pw"), "{json}");
        assert!(json.contains("host:9092"));
    }

    #[test]
    fn not_configured_endpoint_says_so() {
        let r = endpoint_response(None, Err(String::new()), None, Utc::now(), Instant::now());
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["configured"], false);
        assert_eq!(json["reason"], NOT_CONFIGURED);
        assert!(json.get("topics").is_none() && json.get("reachable").is_none());
    }

    // ----- helpers -----

    #[tokio::test]
    async fn run_blocking_returns_an_error_on_timeout() {
        let r = run_blocking(
            || std::thread::sleep(Duration::from_secs(2)),
            Duration::from_millis(100),
        )
        .await;
        assert!(r.unwrap_err().contains("timed out"));
        assert_eq!(run_blocking(|| 7, Duration::from_secs(1)).await, Ok(7));
        let r = run_blocking(|| -> i32 { panic!("boom") }, Duration::from_secs(1)).await;
        assert!(r.unwrap_err().contains("failed"));
    }

    #[test]
    fn pending_group_is_filtered_by_topic_key_and_text() {
        let rec = |topic: &str, key: &str, payload: &str| OutboxRecord {
            topic: topic.into(),
            key: key.into(),
            payload: payload.into(),
        };
        let rows = pending_from(
            vec![
                rec("oms.fills", "o1", r#"{"px":"Alpha"}"#),
                rec("oms.orders", "o2", r#"{"px":"beta"}"#),
                rec("oms.fills", "o3", r#"{"px":"beta"}"#),
            ],
            &cfg(),
        );
        let run = |q: KafkaEventsQuery| {
            let (f, _, _) = parse_query(&q, &cfg()).unwrap();
            rows.iter()
                .filter(|p| f.matches_pending(p))
                .map(|p| p.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(run(q()).len(), 3);
        assert_eq!(
            run(KafkaEventsQuery {
                topic: Some("fills".into()),
                ..q()
            }),
            vec!["o1", "o3"]
        );
        assert_eq!(
            run(KafkaEventsQuery {
                key: Some("o2".into()),
                ..q()
            }),
            vec!["o2"]
        );
        assert_eq!(
            run(KafkaEventsQuery {
                q: Some("ALPHA".into()),
                ..q()
            }),
            vec!["o1"]
        );
    }

    #[test]
    fn scrub_removes_broker_credentials() {
        let mut c = cfg();
        c.brokers = "user:pw@a:9092, b:9092".into();
        assert_eq!(
            scrub("cannot reach user:pw@a:9092", &c),
            "cannot reach a:9092"
        );
    }

    // ----- handler core with a fake source and no database -----

    /// A pool that cannot connect: every outbox read fails fast.
    fn dead_pool() -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(300))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap()
    }

    #[tokio::test]
    async fn list_returns_messages_and_notes_a_failed_outbox_read() {
        let v = view(cfg());
        let connect: Arc<Connect> = Arc::new(|_| Ok(Box::new(Fake { fail_marks: None })));
        let r = build_list(Some(&v), &dead_pool(), connect, &permits(2), &q())
            .await
            .unwrap();
        assert!(r.configured && r.reason.is_none());
        assert_eq!(r.messages.len(), 4);
        assert!(r.errors.iter().any(|e| e.topic == "outbox"));
        // A failed count is reported, not hidden behind the fallback number.
        assert!(r
            .errors
            .iter()
            .any(|e| e.error == "cannot read unsent count"));
    }

    #[tokio::test]
    async fn list_says_busy_when_no_permit_is_free() {
        let v = view(cfg());
        let connect: Arc<Connect> = Arc::new(|_| panic!("must not connect"));
        let r = build_list(Some(&v), &dead_pool(), connect, &permits(0), &q())
            .await
            .unwrap();
        assert!(r.messages.is_empty());
        assert!(r.errors.iter().any(|e| e.error == BUSY));
    }

    #[tokio::test]
    async fn endpoint_says_busy_when_no_permit_is_free() {
        let v = view(cfg());
        let connect: Arc<Connect> = Arc::new(|_| panic!("must not connect"));
        let r = build_endpoint(Some(&v), &dead_pool(), connect, &permits(0)).await;
        assert_eq!((r.reachable, r.error.as_deref()), (Some(false), Some(BUSY)));
    }

    #[tokio::test]
    async fn permit_is_held_until_the_blocking_work_ends() {
        let p = permits(1);
        let r = run_limited(
            &p,
            || std::thread::sleep(Duration::from_millis(600)),
            Duration::from_millis(50),
        )
        .await;
        assert!(r.unwrap_err().contains("timed out"));
        // Timed out, but the thread still runs: the permit is still taken.
        assert_eq!(p.available_permits(), 0);
        assert_eq!(
            run_limited(&p, || 1, Duration::from_secs(1)).await,
            Err(BUSY.to_string())
        );
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(p.available_permits(), 1);
        assert_eq!(run_limited(&p, || 1, Duration::from_secs(1)).await, Ok(1));
    }

    #[test]
    fn endpoint_stops_at_its_deadline() {
        let v = view(cfg());
        let past = Instant::now() - Duration::from_secs(1);
        let r = endpoint_response(
            Some(&v),
            Ok(&Fake { fail_marks: None }),
            None,
            Utc::now(),
            past,
        );
        assert_eq!(r.reachable, Some(false));
        assert!(r.error.unwrap().contains("deadline reached"));
    }

    #[test]
    fn endpoint_scrubs_the_outbox_error() {
        let mut c = cfg();
        c.brokers = "user:pw@host:9092".into();
        let v = view(c);
        v.status
            .record_error("send to user:pw@host:9092 failed", Utc::now());
        let r = endpoint_response(
            Some(&v),
            Ok(&Fake { fail_marks: None }),
            None,
            Utc::now(),
            far(),
        );
        let last = r.outbox.unwrap().last_error.unwrap();
        assert_eq!(last, "send to host:9092 failed");
    }

    #[tokio::test]
    async fn list_with_a_connect_error_is_still_a_result() {
        let v = view(cfg());
        let connect: Arc<Connect> = Arc::new(|_| Err("no consumer".to_string()));
        let r = build_list(Some(&v), &dead_pool(), connect, &permits(2), &q())
            .await
            .unwrap();
        assert!(r.messages.is_empty());
        assert!(r.errors.iter().any(|e| e.error == "no consumer"));
    }

    #[tokio::test]
    async fn list_without_kafka_says_why_and_a_bad_query_is_refused() {
        let connect: Arc<Connect> = Arc::new(|_| panic!("must not connect"));
        let r = build_list(None, &dead_pool(), connect.clone(), &permits(2), &q())
            .await
            .unwrap();
        assert!(!r.configured && r.messages.is_empty());
        assert_eq!(r.reason.as_deref(), Some(NOT_CONFIGURED));
        let bad = KafkaEventsQuery {
            limit: Some(0),
            ..q()
        };
        assert!(build_list(None, &dead_pool(), connect, &permits(2), &bad)
            .await
            .is_err());
    }

    // ----- database tests (throwaway Postgres only) -----

    use crate::strategies::test_support::{dev_pool, state};

    async fn get(
        app: &axum::Router,
        cookie: Option<String>,
        path: &str,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder().uri(path);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let res = app
            .clone()
            .oneshot(req.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn session(pool: &PgPool, admin: bool) -> (String, String) {
        let id = uuid::Uuid::new_v4();
        let code = format!("kafka-api-{id}");
        sqlx::query("INSERT INTO principal (id, code, principal_type, display_name, status) VALUES ($1, $2, 'HUMAN', $2, 'ACTIVE')")
            .bind(id)
            .bind(&code)
            .execute(pool)
            .await
            .unwrap();
        if admin {
            sqlx::query(
                "INSERT INTO principal_admin (principal_id, granted_by) VALUES ($1, 'test')",
            )
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        }
        let ttl = crate::sessions::SessionTtl::default();
        let s = crate::sessions::create_session(
            pool,
            id,
            crate::sessions::AuthMethod::Local,
            true,
            &ttl,
            None,
        )
        .await
        .unwrap();
        (code, s.plaintext)
    }

    fn app(state: &AppState) -> axum::Router {
        admin_routes()
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                crate::auth::admin_middleware,
            ))
            .with_state(state.clone())
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres: OMS_TEST_DATABASE_URL"]
    async fn not_configured_list_still_returns_pending() {
        let pool = dev_pool().await;
        let pf = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'kafka api', 'ACTIVE')",
        )
        .bind(pf)
        .bind(format!("kafka-api-{pf}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO alert (id, kind, portfolio_id, dedupe_key) VALUES ($1, 'test', $2, $3)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(pf)
        .bind(format!("kafka-api-{pf}"))
        .execute(&pool)
        .await
        .unwrap();
        let st = state(pool.clone());
        let (_, token) = session(&pool, true).await;
        let cookie = format!(
            "{}={token}",
            crate::sessions::cookie_name(&st.session_config.cookie_policy)
        );
        let (s, v) = get(&app(&st), Some(cookie.clone()), "/admin/events/kafka").await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["configured"], false);
        assert_eq!(v["reason"], NOT_CONFIGURED);
        assert!(v["messages"].as_array().unwrap().is_empty());
        let mine = v["pending"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["key"] == pf.to_string())
            .count();
        assert_eq!(mine, 1, "{v}");
        assert!(v["pending_total"].as_i64().unwrap() >= 1);
        let (s, v) = get(
            &app(&st),
            Some(cookie.clone()),
            "/admin/events/kafka/endpoint",
        )
        .await;
        assert_eq!(
            (s, v["configured"].clone()),
            (StatusCode::OK, serde_json::json!(false))
        );
        let (s, _) = get(&app(&st), Some(cookie), "/admin/events/kafka?limit=0").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        sqlx::query("DELETE FROM alert WHERE portfolio_id = $1")
            .bind(pf)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM portfolio WHERE id = $1")
            .bind(pf)
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres: OMS_TEST_DATABASE_URL"]
    async fn non_admin_is_refused() {
        let pool = dev_pool().await;
        let st = state(pool.clone());
        let cookie_name = crate::sessions::cookie_name(&st.session_config.cookie_policy);
        let (_, token) = session(&pool, false).await;
        for path in ["/admin/events/kafka", "/admin/events/kafka/endpoint"] {
            let (s, _) = get(&app(&st), Some(format!("{cookie_name}={token}")), path).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{path}");
            let (s, _) = get(&app(&st), None, path).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[test]
    fn routes_are_in_the_openapi_doc() {
        let spec: serde_json::Value = serde_json::from_str(&crate::openapi_json()).unwrap();
        for path in ["/admin/events/kafka", "/admin/events/kafka/endpoint"] {
            assert!(spec["paths"][path]["get"].is_object(), "{path} missing");
        }
    }
}
