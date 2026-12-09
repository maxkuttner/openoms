//! Kafka outbox: every committed order event waits in `kafka_outbox` (filled by a
//! trigger on `order_event`, migration 0033) and every position write waits in
//! `kafka_position_outbox` (a trigger on `position`, migration 0034) until Kafka has
//! acked it. The bridge reads both oldest-first, so an outage only delays
//! events, never drops them.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};

use sqlx::{PgPool, Row};
use tokio::sync::broadcast;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::event_bus::OrderLaneEvent;

const BATCH_SIZE: i64 = 500;
/// Wait after a failed drain before trying again.
const RETRY_SECS: u64 = 5;
/// Backstop when the order lane is quiet: an event queued by a path that did not
/// publish on the bus is still picked up.
const IDLE_RECHECK_SECS: u64 = 30;
/// While failures continue, repeat the warning every this many failed attempts
/// (about every 1–6 minutes, depending on how fast the broker refuses).
const REMIND_EVERY: u32 = 10;

pub struct PositionSnapshot {
    pub net_qty: f64,
    pub avg_cost: f64,
    pub realized_pnl: f64,
}

/// One queued event with the order context its Kafka records need.
pub struct OutboxRow {
    pub global_position: i64,
    pub order_id: Uuid,
    pub event_type: String,
    /// `order_event.payload_json`, verbatim
    pub payload: serde_json::Value,
    pub portfolio_id: Option<Uuid>,
    pub instrument_id: Option<String>,
    pub side: Option<String>,
}

/// One queued position write, with the row as it is now (`None` once deleted).
pub struct PositionChange {
    pub id: i64,
    pub portfolio_id: Uuid,
    pub instrument_id: String,
    pub snapshot: Option<PositionSnapshot>,
}

pub async fn fetch_batch(pool: &PgPool, limit: i64) -> Result<Vec<OutboxRow>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT
            o.global_position, e.order_id, e.event_type, e.payload_json,
            s.portfolio_id, s.instrument_id, s.side
        FROM kafka_outbox o
        JOIN order_event e USING (global_position)
        LEFT JOIN order_state s ON s.order_id = e.order_id
        ORDER BY o.global_position
        LIMIT $1
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| OutboxRow {
            global_position: r.get("global_position"),
            order_id: r.get("order_id"),
            event_type: r.get("event_type"),
            payload: r.get("payload_json"),
            portfolio_id: r.get("portfolio_id"),
            instrument_id: r.get("instrument_id"),
            side: r.get("side"),
        })
        .collect())
}

pub async fn fetch_position_batch(pool: &PgPool, limit: i64) -> Result<Vec<PositionChange>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT
            q.id, q.portfolio_id, q.instrument_id,
            p.net_qty::double precision      AS net_qty,
            p.avg_cost::double precision     AS avg_cost,
            p.realized_pnl::double precision AS realized_pnl
        FROM kafka_position_outbox q
        LEFT JOIN position p ON p.portfolio_id = q.portfolio_id AND p.instrument_id = q.instrument_id
        ORDER BY q.id
        LIMIT $1
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let net_qty: Option<f64> = r.get("net_qty");
            PositionChange {
                id: r.get("id"),
                portfolio_id: r.get("portfolio_id"),
                instrument_id: r.get("instrument_id"),
                snapshot: net_qty.map(|net_qty| PositionSnapshot {
                    net_qty,
                    avg_cost: r.get("avg_cost"),
                    realized_pnl: r.get("realized_pnl"),
                }),
            }
        })
        .collect())
}

/// One unpublished alert (`alert.published_at IS NULL`).
pub struct AlertRow {
    pub id: Uuid,
    pub kind: String,
    pub portfolio_id: Uuid,
    pub instrument_id: Option<i64>,
    pub payload: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

pub async fn fetch_alert_batch(pool: &PgPool, limit: i64) -> Result<Vec<AlertRow>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, kind, portfolio_id, instrument_id, payload, created_at \
         FROM alert WHERE published_at IS NULL ORDER BY created_at, id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| AlertRow {
            id: r.get("id"),
            kind: r.get("kind"),
            portfolio_id: r.get("portfolio_id"),
            instrument_id: r.get("instrument_id"),
            payload: r.get("payload"),
            created_at: r.get("created_at"),
        })
        .collect())
}

pub async fn ack_alerts(pool: &PgPool, ids: &[Uuid]) -> Result<u64, sqlx::Error> {
    let r = sqlx::query("UPDATE alert SET published_at = now() WHERE id = ANY($1) AND published_at IS NULL")
        .bind(ids)
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}

pub async fn ack_positions(pool: &PgPool, ids: &[i64]) -> Result<u64, sqlx::Error> {
    let r = sqlx::query("DELETE FROM kafka_position_outbox WHERE id = ANY($1)")
        .bind(ids)
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}

/// Remove acked events from the outbox. Returns how many rows went.
pub async fn ack(pool: &PgPool, positions: &[i64]) -> Result<u64, sqlx::Error> {
    let r = sqlx::query("DELETE FROM kafka_outbox WHERE global_position = ANY($1)")
        .bind(positions)
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}

pub async fn pending_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM kafka_outbox) + (SELECT count(*) FROM kafka_position_outbox) \
              + (SELECT count(*) FROM alert WHERE published_at IS NULL)",
    )
        .fetch_one(pool)
        .await
}

/// What the bridge last did, for the events page. Cheap to clone: clones share one state.
#[derive(Clone, Default)]
pub struct OutboxStatus(Arc<Mutex<OutboxSnapshot>>);

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct OutboxSnapshot {
    pub last_send_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_error_at: Option<DateTime<Utc>>,
    pub published_total: u64,
}

const MAX_ERROR_CHARS: usize = 200;

impl OutboxStatus {
    pub fn record_published(&self, n: usize, now: DateTime<Utc>) {
        let mut s = self.lock();
        s.published_total += n as u64;
        s.last_send_at = Some(now);
    }

    /// Keeps the text up to 200 characters. A later send does not clear it.
    pub fn record_error(&self, text: &str, now: DateTime<Utc>) {
        let mut s = self.lock();
        s.last_error = Some(text.chars().take(MAX_ERROR_CHARS).collect());
        s.last_error_at = Some(now);
    }

    // The events API reads this in a later step.
    #[allow(dead_code)]
    pub fn snapshot(&self) -> OutboxSnapshot {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OutboxSnapshot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Clone)]
pub struct OutboxTopics {
    pub orders: String,
    pub fills: String,
    pub positions: String,
    pub alerts: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRecord {
    pub topic: String,
    pub key: String,
    pub payload: String,
}

/// The Kafka records one event becomes: always one on the orders topic (the stored
/// payload, verbatim — the same message the direct publish used to send), plus one
/// on fills for a fill or a fee, keyed by order so it shares the order's partition.
/// Positions come from [`position_record`] instead: not every position change is
/// a fill.
pub fn records_for(row: &OutboxRow, topics: &OutboxTopics) -> Vec<OutboxRecord> {
    let order_key = row.order_id.to_string();
    let mut records = vec![OutboxRecord {
        topic: topics.orders.clone(),
        key: order_key.clone(),
        payload: row.payload.to_string(),
    }];
    if matches!(row.event_type.as_str(), "order_partially_filled" | "order_filled") {
        records.push(OutboxRecord {
            topic: topics.fills.clone(),
            key: order_key.clone(),
            payload: serde_json::json!({
                "event": row.payload,
                "portfolio_id": row.portfolio_id,
                "instrument_id": row.instrument_id,
                "side": row.side,
            })
            .to_string(),
        });
    }
    // A fee is its own record on the fills topic (not a fill): flat fee fields so a
    // consumer can book it without unpacking the event. The orders-topic record
    // above already carries the full event.
    if row.event_type == "order_fee_charged" {
        let fee = &row.payload["payload"];
        records.push(OutboxRecord {
            topic: topics.fills.clone(),
            key: order_key,
            payload: serde_json::json!({
                "record": "fee",
                "event": row.payload,
                "portfolio_id": row.portfolio_id,
                "instrument_id": row.instrument_id,
                "execution_id": fee["execution_id"],
                "fee_amount": fee["amount"],
                "fee_currency": fee["currency"],
            })
            .to_string(),
        });
    }
    records
}

/// A position's current state, keyed by what it describes so a compacted topic
/// keeps the latest per position. `None` for a row that no longer exists: only
/// tests and the boot-time rebuild delete position rows, and the rebuild
/// re-inserts in the same transaction.
pub fn position_record(change: &PositionChange, topics: &OutboxTopics) -> Option<OutboxRecord> {
    let p = change.snapshot.as_ref()?;
    Some(OutboxRecord {
        topic: topics.positions.clone(),
        key: format!("{}:{}", change.portfolio_id, change.instrument_id),
        payload: serde_json::json!({
            "portfolio_id": change.portfolio_id,
            "instrument_id": change.instrument_id,
            "net_qty": p.net_qty,
            "avg_cost": p.avg_cost,
            "realized_pnl": p.realized_pnl,
        })
        .to_string(),
    })
}

/// An alert as one record on the alerts topic, keyed by portfolio so a portfolio's
/// alerts stay in order on one partition.
pub fn alert_record(a: &AlertRow, topics: &OutboxTopics) -> OutboxRecord {
    OutboxRecord {
        topic: topics.alerts.clone(),
        key: a.portfolio_id.to_string(),
        payload: serde_json::json!({
            "id": a.id,
            "kind": a.kind,
            "portfolio_id": a.portfolio_id,
            "instrument_id": a.instrument_id,
            "payload": a.payload,
            "created_at": a.created_at,
        })
        .to_string(),
    }
}

#[async_trait::async_trait]
pub trait OutboxSink: Send + Sync {
    /// Publish one record; Ok only once the broker has acked it.
    async fn send(&self, record: &OutboxRecord) -> Result<(), String>;
}

/// Send events in order and stop at the first failure, so nothing later in the
/// batch overtakes it. Returns the global positions whose records were ALL acked,
/// plus the failure, if any. An event that failed part-way is not acked: it is
/// re-sent whole next time, and its already-sent records arrive twice.
pub async fn deliver<K: Copy>(batch: &[(K, Vec<OutboxRecord>)], sink: &dyn OutboxSink) -> (Vec<K>, Option<String>) {
    let mut acked = Vec::with_capacity(batch.len());
    for (global_position, records) in batch {
        for record in records {
            if let Err(e) = sink.send(record).await {
                return (acked, Some(e));
            }
        }
        acked.push(*global_position);
    }
    (acked, None)
}

/// Turns a stream of attempt outcomes into one log line per outage edge, so a
/// broker that stays down for an hour logs twice, not once per retry.
#[derive(Default)]
pub struct OutageLog {
    failed_attempts: u32,
}

#[derive(Debug, PartialEq)]
pub enum Transition {
    WentDown,
    /// Still failing: an outage — or one record that can never be sent, which
    /// holds back every later event — must not go quiet after one line.
    StillDown { failed_attempts: u32 },
    Recovered { failed_attempts: u32 },
}

impl OutageLog {
    pub fn on_attempt(&mut self, ok: bool) -> Option<Transition> {
        match (ok, self.failed_attempts) {
            (true, 0) => None,
            (true, failed_attempts) => {
                self.failed_attempts = 0;
                Some(Transition::Recovered { failed_attempts })
            }
            (false, 0) => {
                self.failed_attempts = 1;
                Some(Transition::WentDown)
            }
            (false, n) => {
                self.failed_attempts = n + 1;
                (n % REMIND_EVERY == 0).then_some(Transition::StillDown { failed_attempts: n + 1 })
            }
        }
    }
}

#[derive(Debug)]
pub enum DrainError {
    Db(sqlx::Error),
    /// `stuck_at` is the global position of the event that could not be sent, the
    /// `kafka_position_outbox` id of the position change, or the alert id.
    Sink { published: usize, stuck_at: String, error: String },
}

/// Publish until the outbox is empty or the sink fails. Returns events published.
pub async fn drain(
    pool: &PgPool,
    sink: &dyn OutboxSink,
    topics: &OutboxTopics,
    batch_size: i64,
) -> Result<usize, DrainError> {
    let mut published = 0;
    loop {
        // Order events first, then position changes, then alerts; each queue is
        // acked by its own key.
        let rows = fetch_batch(pool, batch_size).await.map_err(DrainError::Db)?;
        if !rows.is_empty() {
            let batch: Vec<(i64, Vec<OutboxRecord>)> =
                rows.iter().map(|r| (r.global_position, records_for(r, topics))).collect();
            let (acked, failure) = deliver(&batch, sink).await;
            ack(pool, &acked).await.map_err(DrainError::Db)?;
            published += acked.len();
            if let Some(error) = failure {
                return Err(DrainError::Sink { published, stuck_at: batch[acked.len()].0.to_string(), error });
            }
            continue;
        }
        let changes = fetch_position_batch(pool, batch_size).await.map_err(DrainError::Db)?;
        if !changes.is_empty() {
            let batch: Vec<(i64, Vec<OutboxRecord>)> =
                changes.iter().map(|c| (c.id, position_record(c, topics).into_iter().collect())).collect();
            let (acked, failure) = deliver(&batch, sink).await;
            ack_positions(pool, &acked).await.map_err(DrainError::Db)?;
            published += acked.len();
            if let Some(error) = failure {
                return Err(DrainError::Sink { published, stuck_at: batch[acked.len()].0.to_string(), error });
            }
            continue;
        }
        let alerts = fetch_alert_batch(pool, batch_size).await.map_err(DrainError::Db)?;
        if alerts.is_empty() {
            return Ok(published);
        }
        let batch: Vec<(Uuid, Vec<OutboxRecord>)> = alerts.iter().map(|a| (a.id, vec![alert_record(a, topics)])).collect();
        let (acked, failure) = deliver(&batch, sink).await;
        ack_alerts(pool, &acked).await.map_err(DrainError::Db)?;
        published += acked.len();
        if let Some(error) = failure {
            return Err(DrainError::Sink { published, stuck_at: batch[acked.len()].0.to_string(), error });
        }
    }
}

/// The Kafka bridge: drain the outbox whenever the order lane says something was
/// committed (or the idle timer fires), and retry on a timer while Kafka is down.
/// Runs for the life of the process; nothing on the order path waits on it.
pub async fn run(
    pool: PgPool,
    sink: Arc<dyn OutboxSink>,
    mut order_rx: broadcast::Receiver<OrderLaneEvent>,
    topics: OutboxTopics,
    status: OutboxStatus,
) -> ! {
    let mut outage = OutageLog::default();
    let mut lane_open = true;
    info!("kafka outbox: bridge started");
    loop {
        let caught_up = match drain(&pool, sink.as_ref(), &topics, BATCH_SIZE).await {
            Ok(published) => {
                if published > 0 {
                    status.record_published(published, Utc::now());
                }
                if let Some(Transition::Recovered { failed_attempts }) = outage.on_attempt(true) {
                    info!(failed_attempts, published, "kafka outbox: Kafka recovered, caught up");
                } else if published > 0 {
                    debug!(published, "kafka outbox: published");
                }
                true
            }
            Err(DrainError::Sink { published, stuck_at, error }) => {
                if published > 0 {
                    status.record_published(published, Utc::now());
                }
                status.record_error(&error, Utc::now());
                match outage.on_attempt(false) {
                    Some(Transition::WentDown) => {
                        warn!(%error, published, stuck_at, "kafka outbox: Kafka down, events stay queued until it is back")
                    }
                    Some(Transition::StillDown { failed_attempts }) => {
                        let pending = pending_count(&pool).await.unwrap_or(-1);
                        warn!(
                            %error, failed_attempts, pending, stuck_at,
                            "kafka outbox: still failing; event {stuck_at} and everything after it are held back"
                        )
                    }
                    _ => {}
                }
                false
            }
            Err(DrainError::Db(e)) => {
                status.record_error(&e.to_string(), Utc::now());
                error!(error = %e, "kafka outbox: reading the outbox failed");
                false
            }
        };

        if !caught_up {
            sleep(Duration::from_secs(RETRY_SECS)).await;
            continue;
        }
        tokio::select! {
            r = order_rx.recv(), if lane_open => {
                if matches!(r, Err(broadcast::error::RecvError::Closed)) {
                    lane_open = false;
                }
            }
            _ = sleep(Duration::from_secs(IDLE_RECHECK_SECS)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_store::{NewOrderEvent, OrderEventStore};
    use crate::execution::tests::{remove_seeded, seeded_order};
    use crate::handlers::tests::test_pool;

    #[test]
    fn status_starts_empty() {
        assert_eq!(OutboxStatus::default().snapshot(), OutboxSnapshot::default());
    }

    #[test]
    fn status_records_send_and_error() {
        let status = OutboxStatus::default();
        let t1 = Utc::now();
        status.record_published(3, t1);
        status.record_published(2, t1);
        assert_eq!(status.snapshot().published_total, 5);
        assert_eq!(status.snapshot().last_send_at, Some(t1));

        // 300 two-byte characters: the cut must fall on a character border.
        status.record_error(&"é".repeat(300), t1);
        let snap = status.snapshot();
        assert_eq!(snap.last_error.as_deref().map(|e| e.chars().count()), Some(200));
        assert_eq!(snap.last_error_at, Some(t1));

        // A later send keeps the last error.
        let t2 = t1 + chrono::Duration::seconds(5);
        status.record_published(1, t2);
        let snap = status.snapshot();
        assert!(snap.last_error.is_some());
        assert_eq!(snap.last_send_at, Some(t2));
        assert_eq!(snap.published_total, 6);
    }

    fn event(event_type: &str) -> NewOrderEvent {
        NewOrderEvent {
            event_id: Uuid::new_v4().to_string(),
            event_type: event_type.to_string(),
            actor: "outbox-test".to_string(),
            payload: serde_json::json!({ "probe": event_type }),
            correlation_id: None,
            causation_id: None,
            schema_version: 0,
            occurred_at: None,
        }
    }

    fn topics() -> OutboxTopics {
        OutboxTopics { orders: "orders".into(), fills: "fills".into(), positions: "positions".into(), alerts: "alerts".into() }
    }

    fn row(event_type: &str) -> OutboxRow {
        OutboxRow {
            global_position: 42,
            order_id: Uuid::new_v4(),
            event_type: event_type.to_string(),
            payload: serde_json::json!({ "event_type": event_type, "payload": { "fill_qty": 1.0 } }),
            portfolio_id: Some(Uuid::new_v4()),
            instrument_id: Some("123".to_string()),
            side: Some("buy".to_string()),
        }
    }

    fn json(r: &OutboxRecord) -> serde_json::Value {
        serde_json::from_str(&r.payload).expect("payload is json")
    }

    #[test]
    fn routed_event_goes_to_orders_only() {
        let row = row("order_routed");
        let records = records_for(&row, &topics());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].topic, "orders");
        assert_eq!(records[0].key, row.order_id.to_string());
        assert_eq!(json(&records[0]), row.payload);
    }

    #[test]
    fn fill_fans_out_to_orders_and_fills() {
        let row = row("order_filled");
        let records = records_for(&row, &topics());
        let names: Vec<&str> = records.iter().map(|r| r.topic.as_str()).collect();
        assert_eq!(names, ["orders", "fills"]);
        assert_eq!(json(&records[1])["portfolio_id"], row.portfolio_id.unwrap().to_string());
        assert_eq!(json(&records[1])["event"], row.payload);
    }

    #[test]
    fn fee_event_maps_to_an_outbox_record() {
        let mut row = row("order_fee_charged");
        row.payload = serde_json::json!({
            "event_type": "order_fee_charged",
            "payload": { "fee_id": "f1", "execution_id": "x1", "amount": 1.5, "currency": "BNB", "effect": "other" }
        });
        let records = records_for(&row, &topics());
        let names: Vec<&str> = records.iter().map(|r| r.topic.as_str()).collect();
        assert_eq!(names, ["orders", "fills"]);
        let fee = json(&records[1]);
        assert_eq!(fee["record"], "fee");
        assert_eq!(fee["fee_amount"], 1.5);
        assert_eq!(fee["fee_currency"], "BNB");
        assert_eq!(fee["execution_id"], "x1");
        assert_eq!(fee["portfolio_id"], row.portfolio_id.unwrap().to_string());
    }

    #[test]
    fn position_change_publishes_the_current_row() {
        let portfolio_id = Uuid::new_v4();
        let change = PositionChange {
            id: 7,
            portfolio_id,
            instrument_id: "123".into(),
            snapshot: Some(PositionSnapshot { net_qty: 2.5, avg_cost: 100.0, realized_pnl: 1.0 }),
        };
        let r = position_record(&change, &topics()).expect("a record");
        assert_eq!(r.topic, "positions");
        assert_eq!(r.key, format!("{portfolio_id}:123"));
        assert_eq!(json(&r)["net_qty"], 2.5);
        assert_eq!(json(&r)["instrument_id"], "123");
    }

    #[test]
    fn deleted_position_row_publishes_nothing() {
        let change = PositionChange { id: 7, portfolio_id: Uuid::new_v4(), instrument_id: "1".into(), snapshot: None };
        assert!(position_record(&change, &topics()).is_none());
    }

    /// Records every send it accepts; from send number `fail_from` (0-based, counting
    /// attempts) on, refuses — until `fail_from` is cleared, which brings it back up.
    #[derive(Default)]
    struct FakeSink {
        sent: std::sync::Mutex<Vec<OutboxRecord>>,
        attempts: std::sync::atomic::AtomicUsize,
        fail_from: std::sync::Mutex<Option<usize>>,
    }

    impl FakeSink {
        fn failing_from(n: usize) -> Self {
            Self { fail_from: std::sync::Mutex::new(Some(n)), ..Default::default() }
        }
        fn sent(&self) -> Vec<OutboxRecord> {
            self.sent.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl OutboxSink for FakeSink {
        async fn send(&self, record: &OutboxRecord) -> Result<(), String> {
            let n = self.attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if matches!(*self.fail_from.lock().unwrap(), Some(f) if n >= f) {
                return Err("broker down".into());
            }
            self.sent.lock().unwrap().push(record.clone());
            Ok(())
        }
    }

    fn rec(tag: &str) -> OutboxRecord {
        OutboxRecord { topic: "orders".into(), key: tag.into(), payload: tag.into() }
    }

    #[tokio::test]
    async fn all_acked_when_sink_is_up() {
        let sink = FakeSink::default();
        let batch = vec![(1, vec![rec("a")]), (2, vec![rec("b")]), (3, vec![rec("c")])];
        let (acked, err) = deliver(&batch, &sink).await;
        assert_eq!(acked, vec![1, 2, 3]);
        assert!(err.is_none());
        assert_eq!(sink.sent(), vec![rec("a"), rec("b"), rec("c")]);
    }

    #[tokio::test]
    async fn stops_at_first_failed_event() {
        let sink = FakeSink::failing_from(1);
        let batch = vec![(1, vec![rec("a")]), (2, vec![rec("b")]), (3, vec![rec("c")])];
        let (acked, err) = deliver(&batch, &sink).await;
        assert_eq!(acked, vec![1]);
        assert!(err.is_some());
        assert_eq!(sink.attempts.load(std::sync::atomic::Ordering::SeqCst), 2, "event 3 must not be tried");
    }

    #[tokio::test]
    async fn partially_sent_event_is_not_acked() {
        let sink = FakeSink::failing_from(1);
        let (acked, err) = deliver(&[(1, vec![rec("orders"), rec("fills")])], &sink).await;
        assert!(acked.is_empty());
        assert!(err.is_some());
    }

    /// A record that can never be sent (missing topic, too large) blocks every
    /// later event; a single "down" line would hide that for good.
    #[test]
    fn long_outage_is_re_reported_periodically() {
        let mut log = OutageLog::default();
        let seen: Vec<Option<Transition>> = (0..=REMIND_EVERY).map(|_| log.on_attempt(false)).collect();
        assert_eq!(seen[0], Some(Transition::WentDown));
        assert!(seen[1..REMIND_EVERY as usize].iter().all(Option::is_none));
        assert_eq!(seen[REMIND_EVERY as usize], Some(Transition::StillDown { failed_attempts: REMIND_EVERY + 1 }));
    }

    #[test]
    fn outage_log_reports_each_transition_once() {
        let mut log = OutageLog::default();
        let seen: Vec<Option<Transition>> =
            [true, false, false, false, true, true].into_iter().map(|ok| log.on_attempt(ok)).collect();
        assert_eq!(
            seen,
            vec![None, Some(Transition::WentDown), None, None, Some(Transition::Recovered { failed_attempts: 3 }), None]
        );
    }

    /// The spec's phase 2 success test: Kafka down, then up — no event missing,
    /// none out of order. Batch size 2 so catch-up has to loop. Drains the shared
    /// dev outbox, so other pending rows may interleave: only this order's
    /// records are checked.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn kafka_down_then_up_publishes_everything_in_order() {
        let _outbox = OUTBOX.lock().await;
        let pool = test_pool().await;
        let (order_id, _, _) = seeded_order(&pool, 0).await;
        let events: Vec<NewOrderEvent> = (0..5)
            .map(|i| NewOrderEvent { payload: serde_json::json!({ "seq": i }), ..event("order_routed") })
            .collect();
        OrderEventStore::new(pool.clone()).append_events(order_id, 0, &events).await.expect("append");
        let sink = FakeSink::failing_from(2);

        let down = drain(&pool, &sink, &topics(), 2).await;
        *sink.fail_from.lock().unwrap() = None;
        let up = drain(&pool, &sink, &topics(), 2).await;
        let left = rows_for(&pool, order_id).await;
        remove_seeded(&pool, order_id).await;

        assert!(matches!(down, Err(DrainError::Sink { .. })));
        assert!(up.is_ok());
        let key = order_id.to_string();
        let ids: Vec<String> = sink
            .sent()
            .iter()
            .filter(|r| r.key == key)
            .map(|r| serde_json::from_str::<serde_json::Value>(&r.payload).unwrap()["seq"].to_string())
            .collect();
        assert_eq!(ids, ["0", "1", "2", "3", "4"], "every event once, in append order");
        assert!(left.is_empty(), "outbox drained");
    }

    /// An allocation transfer moves a position with no order event at all; both
    /// sides must still reach the positions topic. Drains the shared dev outbox.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn transfer_queues_both_positions() {
        let _outbox = OUTBOX.lock().await;
        let pool = test_pool().await;
        let (order_id, from, instrument_id) = seeded_order(&pool, 0).await;
        let to = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
            .bind(to)
            .bind(format!("ZZPORT{}", &to.simple().to_string()[..8]))
            .execute(&pool)
            .await
            .expect("seed portfolio");
        let mut conn = pool.acquire().await.expect("conn");
        crate::positions::persist_transfer(&mut conn, from, to, &instrument_id, crate::domain::orders::state::OrderSide::Buy, 1.0, 100.0)
            .await
            .expect("transfer");
        drop(conn);

        let sink = FakeSink::default();
        drain(&pool, &sink, &topics(), 500).await.expect("drain");
        sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(to).execute(&pool).await.expect("rm position");
        sqlx::query("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1").bind(to).execute(&pool).await.expect("rm queued");
        sqlx::query("DELETE FROM portfolio WHERE id = $1").bind(to).execute(&pool).await.expect("rm portfolio");
        remove_seeded(&pool, order_id).await;

        let sent = sink.sent();
        let to_side = sent
            .iter()
            .find(|r| r.topic == "positions" && r.key == format!("{to}:{instrument_id}"))
            .expect("destination published");
        assert_eq!(json(to_side)["net_qty"], 1.0);
        assert!(sent.iter().any(|r| r.key == format!("{from}:{instrument_id}")), "source published");
    }

    /// The outbox is one shared table and some tests drain all of it; run the
    /// outbox DB tests one at a time so a drain can't swallow another test's rows.
    static OUTBOX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn rows_for(pool: &PgPool, order_id: Uuid) -> Vec<OutboxRow> {
        fetch_batch(pool, 10_000)
            .await
            .expect("fetch batch")
            .into_iter()
            .filter(|r| r.order_id == order_id)
            .collect()
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn appended_event_is_queued_with_its_order_context() {
        let _outbox = OUTBOX.lock().await;
        let pool = test_pool().await;
        let (order_id, portfolio_id, _) = seeded_order(&pool, 0).await;
        let ev = event("order_routed");
        let r = OrderEventStore::new(pool.clone())
            .append_events(order_id, 0, std::slice::from_ref(&ev))
            .await
            .expect("append");

        let rows = rows_for(&pool, order_id).await;
        let acked = ack(&pool, &r.global_positions).await.expect("ack");
        remove_seeded(&pool, order_id).await;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].global_position, r.global_positions[0]);
        assert_eq!(rows[0].event_type, "order_routed");
        assert_eq!(rows[0].portfolio_id, Some(portfolio_id));
        assert_eq!(rows[0].payload, ev.payload);
        assert_eq!(acked, 1);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn rolled_back_append_queues_nothing() {
        let _outbox = OUTBOX.lock().await;
        let pool = test_pool().await;
        let order_id = Uuid::new_v4();
        let mut tx = pool.begin().await.expect("begin");
        OrderEventStore::new(pool.clone())
            .append_events_in_tx(&mut tx, order_id, 0, &[event("order_submitted")])
            .await
            .expect("append");
        tx.rollback().await.expect("rollback");

        assert!(rows_for(&pool, order_id).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn ack_removes_only_named_rows() {
        let _outbox = OUTBOX.lock().await;
        let pool = test_pool().await;
        let order_id = Uuid::new_v4();
        let r = OrderEventStore::new(pool.clone())
            .append_events(order_id, 0, &[event("order_submitted"), event("order_routed")])
            .await
            .expect("append");

        ack(&pool, &r.global_positions[..1]).await.expect("ack first");
        let left: Vec<i64> = rows_for(&pool, order_id).await.iter().map(|r| r.global_position).collect();
        ack(&pool, &r.global_positions[1..]).await.expect("ack second");

        assert_eq!(left, vec![r.global_positions[1]]);
    }
}
