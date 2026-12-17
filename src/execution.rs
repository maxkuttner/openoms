//! Applies broker-neutral execution reports to orders.
//!
//! A connector turns a venue trade update into an [`ExecutionReport`] keyed by our order UUID.
//! [`process_execution_report`] loads the order aggregate and applies the report through the state machine.
//! One transaction updates `order_state`, the position projection, and the event log.
//! The outbox trigger queues the new events for Kafka. After commit, the bus order lane gets the events.
//!
//! Production venue fills go through `ingest`: venue trade times, exec-id dedupe in `venue_fill`.
//! The engine uses this path for rejects, cancels, and tests.
//! A fill here has no venue time. It trades at its booking time and gets `trade_time_estimated`.
//! A fill whose execution id is already booked on the order is a no-op.

use chrono::{SubsecRound, Utc};
use sqlx::{PgPool, Row};
use tracing::{info, warn};
use uuid::Uuid;

use crate::domain::orders::aggregate::{EventMetadata, OrderAggregate};
use crate::domain::orders::commands::{ExecutionReport, OrderCommand, ReceiveExecutionReport};
use crate::domain::orders::events::OrderEventPayload;
use crate::domain::orders::state::OrderAggregateState;
use crate::event_bus::{publish_appended, EventBus, OrderLaneEvent};
use crate::event_store::{NewOrderEvent, OrderEventStore};
use crate::handlers::{parse_order_side, parse_order_status, parse_order_type, parse_time_in_force};
use crate::positions;

/// Signals an optimistic-concurrency version conflict. The caller retries.
#[derive(Debug)]
pub(crate) struct ConcurrencyRetry {
    pub(crate) expected: i64,
    pub(crate) actual: i64,
}
impl std::fmt::Display for ConcurrencyRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "version conflict (expected {}, actual {})", self.expected, self.actual)
    }
}
impl std::error::Error for ConcurrencyRetry {}

/// Applies one execution report to `order_id` and retries on version conflicts.
/// A fast fill (a Binance market order) can race the OrderRouted version bump.
/// The retry re-reads and re-applies the report, so the fill is not dropped.
pub async fn process_execution_report(
    pool: &PgPool,
    order_id: Uuid,
    report: ExecutionReport,
    actor: &str,
    bus: Option<&EventBus>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    retry_on_conflict(order_id, "execution", || apply_once(pool, order_id, report.clone(), actor, bus)).await
}

/// Runs `attempt` up to five times while it fails with [`ConcurrencyRetry`].
/// The wait grows after each failure.
pub(crate) async fn retry_on_conflict<T, F, Fut>(
    order_id: Uuid,
    what: &str,
    mut attempt_once: F,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error + Send + Sync>>>,
{
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        match attempt_once().await {
            Ok(v) => return Ok(v),
            Err(e) if e.downcast_ref::<ConcurrencyRetry>().is_some() => {
                if attempt == MAX_ATTEMPTS {
                    return Err(e);
                }
                warn!(order_id = %order_id, attempt, "{what}: {e}, retrying");
                tokio::time::sleep(std::time::Duration::from_millis(50 * attempt as u64)).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// The order's current state from `order_state`, or `None` if the order does not exist.
fn is_fill_event(e: &crate::domain::orders::events::OrderDomainEvent) -> bool {
    matches!(e.payload, OrderEventPayload::OrderPartiallyFilled { .. } | OrderEventPayload::OrderFilled { .. })
}

pub(crate) async fn load_state(
    conn: &mut sqlx::PgConnection,
    order_id: Uuid,
) -> Result<Option<OrderAggregateState>, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT
            order_id, client_order_id, portfolio_id, account_id, instrument_id,
            side, order_type, time_in_force,
            limit_price::double precision AS limit_price,
            stop_price::double precision AS stop_price,
            synthetic, trail_amount::double precision AS trail_amount,
            trail_percent::double precision AS trail_percent,
            trail_ref::double precision AS trail_ref, armed_at, reduce_only, post_only,
            original_qty::double precision AS original_qty,
            leaves_qty::double precision AS leaves_qty,
            cum_qty::double precision AS cum_qty,
            avg_px::double precision AS avg_px,
            status, resume_to_status, version, origin
        FROM order_state
        WHERE order_id = $1
        "#,
    )
    .bind(order_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };

    // Reuse the handler parse helpers. Map errors to strings for the boxed error type.
    let side = parse_order_side(row.get("side")).map_err(|e| e.message.clone())?;
    let order_type = parse_order_type(row.get("order_type")).map_err(|e| e.message.clone())?;
    let time_in_force = parse_time_in_force(row.get("time_in_force")).map_err(|e| e.message.clone())?;
    let status = parse_order_status(row.get("status")).map_err(|e| e.message.clone())?;
    let resume_to_status = row
        .get::<Option<String>, _>("resume_to_status")
        .map(parse_order_status)
        .transpose()
        .map_err(|e| e.message.clone())?;

    let state = OrderAggregateState {
        order_id: row.get::<Uuid, _>("order_id").to_string(),
        client_order_id: row.get("client_order_id"),
        portfolio_id: row.get::<Uuid, _>("portfolio_id").to_string(),
        account_id: row.get::<Uuid, _>("account_id").to_string(),
        instrument_id: row.get("instrument_id"),
        side,
        order_type,
        time_in_force,
        limit_price: row.get("limit_price"),
        stop_price: row.get("stop_price"),
        original_qty: row.get("original_qty"),
        leaves_qty: row.get("leaves_qty"),
        cum_qty: row.get("cum_qty"),
        avg_px: row.get("avg_px"),
        status,
        resume_to_status,
        version: row.get("version"),
        observed: row.get::<String, _>("origin") == "EXTERNAL",
        synthetic: row.get("synthetic"),
        trail_amount: row.get("trail_amount"),
        trail_percent: row.get("trail_percent"),
        trail_ref: row.get("trail_ref"),
        armed_at: row.get("armed_at"),
        reduce_only: row.get("reduce_only"),
        post_only: row.get("post_only"),
    };
    Ok(Some(state))
}

async fn apply_once(
    pool: &PgPool,
    order_id: Uuid,
    report: ExecutionReport,
    actor: &str,
    bus: Option<&EventBus>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let event_store = OrderEventStore::new(pool.clone());
    let mut tx = pool.begin().await?;
    crate::contingency::lock_group(&mut tx, order_id).await?;

    let state = match load_state(&mut tx, order_id).await? {
        Some(s) => s,
        // TODO: If the OMS is supposed to act as a projection for external quoting engines,
        //  trading algorithms, etc., we should be able to handle the case where the order is
        //  not found in the DB.
        None => {
            warn!(order_id = %order_id, "execution: order not found in DB, skipping");
            return Ok(());
        }
    };

    // An observed (external) order has the venue's status.
    // It still takes fills until the booked cumulative quantity reaches the order quantity.
    let takes_fill = state.observed
        && matches!(report, ExecutionReport::Fill { .. })
        && state.cum_qty < state.original_qty;
    if state.status.is_terminal() && !takes_fill {
        warn!(order_id = %order_id, status = state.status.as_str(), "execution: order already in terminal state, skipping duplicate event");
        return Ok(());
    }
    // A fill whose execution id is already booked on this order is a replay. Skip it.
    if let ExecutionReport::Fill { execution_id, .. } = &report {
        let booked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM order_event WHERE order_id = $1 \
             AND event_type IN ('order_partially_filled', 'order_filled') \
             AND payload_json->'payload'->>'execution_id' = $2)",
        )
        .bind(order_id)
        .bind(execution_id)
        .fetch_one(&mut *tx)
        .await?;
        if booked {
            info!(order_id = %order_id, execution_id, "execution: fill already booked, skipping replay");
            return Ok(());
        }
    }

    let expected_version = state.version;
    let aggregate = OrderAggregate::from_state(state);
    let metadata = EventMetadata {
        event_id: Uuid::new_v4().to_string(),
        timestamp: Utc::now(),
        actor: actor.to_string(),
        occurred_at: None,
    };

    let cmd = ReceiveExecutionReport {
        order_id: order_id.to_string(),
        report,
    };

    let mut events = match aggregate.decide(OrderCommand::ReceiveExecutionReport(cmd), metadata) {
        Ok(evts) => evts,
        Err(rejection) => {
            warn!(order_id = %order_id, reason = %rejection.message, "execution: state machine rejected execution report, skipping");
            return Ok(());
        }
    };
    // A fill without a venue time trades at its booking time. Store that time as occurred_at,
    // cut to the database's microsecond precision. The position then compares the same key
    // that a rebuild orders by. Flag the fill as an estimate.
    let mut estimated = std::collections::HashSet::new();
    for event in events.iter_mut().filter(|e| is_fill_event(e)) {
        if event.occurred_at.is_none() {
            estimated.insert(event.event_id.clone());
            event.occurred_at = Some(event.timestamp.trunc_subsecs(6));
        }
    }

    let mut applied = aggregate;
    for event in &events {
        applied.apply(event).map_err(|e| format!("apply failed: {e:?}"))?;
    }

    let new_state = applied.state.ok_or("missing aggregate state after apply")?;
    let trade_time = |e: &crate::domain::orders::events::OrderDomainEvent| e.occurred_at.unwrap_or(e.timestamp);
    let last_trade = events.iter().filter(|e| is_fill_event(e)).map(trade_time).max();

    sqlx::query(
        r#"
        UPDATE order_state
        SET
            status          = $2,
            leaves_qty      = $3,
            cum_qty         = $4,
            avg_px          = $5,
            version         = $6,
            last_trade_at   = GREATEST(last_trade_at, $8),
            updated_at      = now()
        WHERE order_id = $1 AND version = $7
        "#,
    )
    .bind(order_id)
    .bind(new_state.status.as_str())
    .bind(new_state.leaves_qty)
    .bind(new_state.cum_qty)
    .bind(new_state.avg_px)
    .bind(new_state.version)
    .bind(expected_version)
    .bind(last_trade)
    .execute(&mut *tx)
    .await?;

    let new_events: Vec<NewOrderEvent> = events
        .iter()
        .map(|e| {
            let mut payload = serde_json::to_value(e).unwrap_or_default();
            if estimated.contains(&e.event_id) {
                payload["trade_time_estimated"] = serde_json::json!(true);
            }
            NewOrderEvent {
                event_id: e.event_id.clone(),
                event_type: e.event_type.as_str().to_string(),
                actor: e.actor.clone(),
                payload,
                correlation_id: None,
                causation_id: None,
                schema_version: 0,
                occurred_at: e.occurred_at,
            }
        })
        .collect();

    let appended = event_store
        .append_events_in_tx(&mut tx, order_id, expected_version, &new_events)
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
            match e {
                crate::event_store::EventStoreError::Concurrency(c) => {
                    Box::new(ConcurrencyRetry { expected: c.expected, actual: c.actual })
                }
                other => format!("event store error: {other:?}").into(),
            }
        })?;

    // Update the position projection from any fill events, in the same transaction.
    // It commits atomically with the order_state update and the event append above.
    // The events go first, because a late fill rebuilds the position from the log.
    let portfolio_uuid = Uuid::parse_str(&new_state.portfolio_id)?;
    let mut any_fill = false;
    for event in &events {
        let (fill_qty, fill_price, execution_id) = match &event.payload {
            OrderEventPayload::OrderPartiallyFilled { fill_qty, fill_price, execution_id, .. }
            | OrderEventPayload::OrderFilled { fill_qty, fill_price, execution_id, .. } => {
                (*fill_qty, *fill_price, execution_id.as_str())
            }
            _ => continue,
        };
        any_fill = true;
        let rebuilt = positions::persist_fill(
            &mut *tx,
            portfolio_uuid,
            &new_state.instrument_id,
            new_state.side,
            fill_qty,
            fill_price,
            trade_time(event),
            execution_id,
        )
        .await?;
        if rebuilt {
            break;
        }
    }

    // A fill cancels the siblings of its order. A closed entry releases or cancels its exit legs.
    let followup = crate::contingency::on_booked(&mut tx, &new_state, any_fill).await?;

    tx.commit().await?;

    info!(order_id = %order_id, status = new_state.status.as_str(), "execution report applied");
    if let Some(bus) = bus {
        followup.send(pool, bus).await;
    }

    if let Some(bus) = bus {
        publish_appended(bus, order_id, &new_events, &appended);
        // Quote feeds re-read the held set on this event, to price newly held instruments.
        if any_fill {
            bus.risk_poke().poke();
            bus.publish_order(OrderLaneEvent::PositionChanged {
                portfolio_id: portfolio_uuid,
                instrument_id: new_state.instrument_id.clone(),
            });
        }
    }


    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::orders::commands::ExecutionReport;
    use crate::event_bus::{EventBus, OrderLaneEvent};
    use crate::handlers::tests::{seed_instrument, seed_order_state, seed_principal, test_pool};
    use tokio::sync::broadcast::error::TryRecvError;

    fn fill() -> ExecutionReport {
        ExecutionReport::Fill {
            execution_id: Uuid::new_v4().to_string(),
            fill_qty: 1.0,
            fill_price: 100.0,
            venue: "TEST".to_string(),
        }
    }

    /// `seed_order_state` writes `version = 1` with no events behind it.
    /// The event store checks versions against the log. `version` picks the side of that check.
    /// Returns (order, portfolio, instrument).
    pub(crate) async fn seeded_order(pool: &PgPool, version: i64) -> (Uuid, Uuid, String) {
        let (principal_id, _) = seed_principal(pool, "bus-fill").await;
        let instrument_id = seed_instrument(pool, "BUSFILL").await;
        let order_id = seed_order_state(pool, principal_id, instrument_id, "bus-fill").await;
        let portfolio_id: Uuid = sqlx::query_scalar(
            "UPDATE order_state SET version = $2 WHERE order_id = $1 RETURNING portfolio_id",
        )
        .bind(order_id)
        .bind(version)
        .fetch_one(pool)
        .await
        .expect("set version");
        (order_id, portfolio_id, instrument_id.to_string())
    }

    /// Removes everything `seeded_order` and the code under test wrote.
    /// Runs then leave no held positions or unpublished outbox rows in the shared dev DB.
    /// The order's events stay, because `order_event` is append-only and refuses deletes.
    pub(crate) async fn remove_seeded(pool: &PgPool, order_id: Uuid) {
        let mut tx = pool.begin().await.expect("begin cleanup");
        sqlx::query("DELETE FROM order_fee WHERE order_id = $1")
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .expect("delete order_fee rows");
        sqlx::query(
            "DELETE FROM kafka_outbox WHERE global_position IN \
             (SELECT global_position FROM order_event WHERE order_id = $1)",
        )
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .expect("delete outbox rows");
        let row = sqlx::query(
            "DELETE FROM order_state WHERE order_id = $1 \
             RETURNING principal_id, portfolio_id, account_id, broker_connection_code, instrument_id",
        )
        .bind(order_id)
        .fetch_one(&mut *tx)
        .await
        .expect("delete order_state");
        let portfolio_id: Uuid = row.get("portfolio_id");
        let instrument_id: String = row.get("instrument_id");
        for (sql, bind) in [
            ("DELETE FROM position WHERE portfolio_id = CAST($1 AS uuid)", portfolio_id.to_string()),
            ("DELETE FROM account WHERE id = CAST($1 AS uuid)", row.get::<Uuid, _>("account_id").to_string()),
            ("DELETE FROM broker_connection WHERE code = $1", row.get("broker_connection_code")),
            // a sweep (this test's or a parallel one) may have raised an alert on it
            ("DELETE FROM alert WHERE portfolio_id = CAST($1 AS uuid)", portfolio_id.to_string()),
            ("DELETE FROM portfolio WHERE id = CAST($1 AS uuid)", portfolio_id.to_string()),
            ("DELETE FROM principal WHERE id = CAST($1 AS uuid)", row.get::<Uuid, _>("principal_id").to_string()),
            ("DELETE FROM instrument WHERE id = CAST($1 AS bigint)", instrument_id),
            // last: deleting the position above queued one more change
            ("DELETE FROM kafka_position_outbox WHERE portfolio_id = CAST($1 AS uuid)", portfolio_id.to_string()),
        ] {
            sqlx::query(sql).bind(bind).execute(&mut *tx).await.expect(sql);
        }
        tx.commit().await.expect("commit cleanup");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn fill_publishes_appended_then_position_changed() {
        let pool = test_pool().await;
        let (order_id, portfolio_id, instrument_id) = seeded_order(&pool, 0).await;
        let bus = EventBus::new();
        let mut rx = bus.subscribe_order();
        let poke = bus.risk_poke().clone();

        let applied = process_execution_report(&pool, order_id, fill(), "bus-test", Some(&bus)).await;
        // a booked fill wakes the daily-loss watcher
        let poked = tokio::time::timeout(std::time::Duration::from_millis(100), poke.notified()).await.is_ok();
        let mut got = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            got.push(ev);
        }
        // before any assert, so a failing run cleans up too
        remove_seeded(&pool, order_id).await;

        applied.expect("apply fill");
        assert!(poked, "fill pokes the risk watcher");
        let (last, appended) = got.split_last().expect("events published");
        assert!(!appended.is_empty());
        assert!(appended
            .iter()
            .all(|ev| matches!(ev, OrderLaneEvent::Appended { order_id: o, .. } if *o == order_id)));
        assert_eq!(*last, OrderLaneEvent::PositionChanged { portfolio_id, instrument_id });
    }

    /// An external order the venue reported Filled before its fills were
    /// booked still books fills until booked cum reaches quantity, and keeps
    /// its Filled status; past quantity the engine skips it as before.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn engine_fill_on_observed_filled_order_books_until_qty() {
        let pool = test_pool().await;
        let (order_id, _, _) = seeded_order(&pool, 0).await;
        sqlx::query(
            "UPDATE order_state SET origin = 'EXTERNAL', status = 'filled', original_qty = 2, \
             leaves_qty = 2, cum_qty = 0, avg_px = NULL WHERE order_id = $1",
        )
        .bind(order_id)
        .execute(&pool)
        .await
        .expect("make observed-filled");

        let mut results = Vec::new();
        for _ in 0..3 {
            results.push(process_execution_report(&pool, order_id, fill(), "obs-test", None).await.is_ok());
        }
        let (cum, status, order_trade, position_trade): (f64, String, Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as(
                "SELECT os.cum_qty::double precision, os.status, os.last_trade_at, p.last_trade_at \
                 FROM order_state os LEFT JOIN position p \
                   ON p.portfolio_id = os.portfolio_id AND p.instrument_id = os.instrument_id \
                 WHERE os.order_id = $1",
            )
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .expect("read state");
        remove_seeded(&pool, order_id).await;

        assert_eq!(results, vec![true, true, true]);
        assert_eq!(cum, 2.0);
        assert_eq!(status, "filled");
        // a fill without a venue time trades at its booking time
        assert!(order_trade.is_some_and(|t| (Utc::now() - t).num_seconds().abs() < 60));
        assert_eq!(order_trade, position_trade);
    }

    /// A fill replayed with the same execution id books once, even on an observed
    /// order that still takes fills; the booked fill's trade time is marked an
    /// estimate (the engine has no venue time).
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn engine_replayed_fill_on_observed_order_books_once() {
        let pool = test_pool().await;
        let (order_id, _, _) = seeded_order(&pool, 0).await;
        sqlx::query(
            "UPDATE order_state SET origin = 'EXTERNAL', status = 'filled', original_qty = 3, \
             leaves_qty = 3, cum_qty = 0, avg_px = NULL WHERE order_id = $1",
        )
        .bind(order_id)
        .execute(&pool)
        .await
        .expect("make observed-filled");

        let report = fill();
        let mut results = Vec::new();
        for _ in 0..2 {
            results.push(process_execution_report(&pool, order_id, report.clone(), "obs-test", None).await.is_ok());
        }
        let cum: f64 = sqlx::query_scalar("SELECT cum_qty::double precision FROM order_state WHERE order_id = $1")
            .bind(order_id).fetch_one(&pool).await.expect("cum");
        let fills: Vec<Option<bool>> = sqlx::query_scalar(
            "SELECT (payload_json->>'trade_time_estimated')::bool FROM order_event \
             WHERE order_id = $1 AND event_type IN ('order_partially_filled', 'order_filled')",
        )
        .bind(order_id).fetch_all(&pool).await.expect("fills");
        let net: Option<f64> = sqlx::query_scalar(
            "SELECT p.net_qty::double precision FROM position p JOIN order_state os \
               ON p.portfolio_id = os.portfolio_id AND p.instrument_id = os.instrument_id WHERE os.order_id = $1",
        )
        .bind(order_id).fetch_optional(&pool).await.expect("position");
        remove_seeded(&pool, order_id).await;

        assert_eq!(results, vec![true, true]);
        assert_eq!(cum, 1.0);
        assert_eq!(fills, vec![Some(true)]);
        assert_eq!(net, Some(1.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn failed_append_publishes_nothing() {
        let pool = test_pool().await;
        // order_state says version 1, the log says 0: the append is refused
        let (order_id, _, _) = seeded_order(&pool, 1).await;
        let bus = EventBus::new();
        let mut rx = bus.subscribe_order();

        let applied = apply_once(&pool, order_id, fill(), "bus-test", Some(&bus)).await;
        remove_seeded(&pool, order_id).await;

        let err = applied.expect_err("version conflict");

        assert!(err.downcast_ref::<ConcurrencyRetry>().is_some());
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }
}
