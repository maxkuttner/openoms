//! Watches armed synthetic stops. A new mark wakes it, and it also runs every 30 s.
//! Each pass reads the armed rows from the database, so a restart loses nothing.
//! A trailing stop ratchets by an order event. A crossed stop goes to `trigger_stop`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::domain::orders::aggregate::{EventMetadata, OrderAggregate};
use crate::domain::orders::commands::{MoveStop, OrderCommand};
use crate::domain::orders::state::{OrderAggregateState, OrderStatus};
use crate::event_bus::publish_appended;
use crate::event_store::OrderEventStore;
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::handlers::{domain_event_to_new_event, internal, map_rejection_to_api_error, ApiError};
use crate::order_entry::{state_from_row, trigger_stop, TriggerOutcome, STATE_COLUMNS};
use crate::risk_watch::Poke;
use crate::stops::{decide, Decision, Quote, StopSpec};

const TICK: Duration = Duration::from_secs(30);
const DEBOUNCE: Duration = Duration::from_secs(1);
const ACTOR: &str = "stop_watch";

pub(crate) const JOB: JobSpec = JobSpec {
    name: "stop_watch",
    title: "Stop watch",
    description: "Fires armed synthetic stops when the mark crosses them.",
    schedule: Schedule::OnEvent { fallback: TICK },
};

/// Run the watcher for good. A panic in `run` would end its task without a
/// sound, and stops would stop working. So restart it after a short wait.
pub async fn supervise(state: AppState, poke: Poke) {
    loop {
        match tokio::spawn(run(state.clone(), poke.clone())).await {
            Ok(()) => return,
            Err(e) => {
                error!(error = %e, "stop watch stopped; restarting in 5 s");
                registry::panicked(JOB.name, &e.to_string());
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Check at once (a restart must not wait for a mark), then wait for a poke or
/// the tick, wait 1 s so a burst makes one pass, and check again.
pub async fn run(state: AppState, poke: Poke) {
    registry::register(&JOB);
    loop {
        registry::run(JOB.name, || async {
            let result = pass(&state, Utc::now()).await;
            match &result {
                Ok(0) => {}
                Ok(n) => info!(fired = n, "stop watch: stops fired"),
                Err(e) => error!(error = %e, "stop watch: pass failed"),
            }
            pass_of(result.map_err(|e| e.to_string()))
        })
        .await;
        poke.wait(TICK).await;
        tokio::time::sleep(DEBOUNCE).await;
        // A poke during the wait is covered by the next pass.
        poke.drain().await;
    }
}

fn pass_of(result: Result<usize, String>) -> Pass {
    match result {
        Ok(0) => Pass::Idle,
        Ok(n) => Pass::done(format!("{n} stops fired")),
        Err(e) => Pass::failed(e),
    }
}

/// One look at every armed stop. Returns how many it fired.
/// A mark that is stale, one-sided or older than the arming never fires (see `stops::decide`).
pub async fn pass(state: &AppState, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS} FROM order_state WHERE status = 'armed' AND synthetic AND NOT release_on_fill ORDER BY armed_at, order_id"
    ))
    .fetch_all(state.pool())
    .await?;
    let mut fired = 0;
    for row in rows {
        let order = match state_from_row(&row) {
            Ok(order) => order,
            Err(e) => {
                error!(error = %e.message, "stop watch: unreadable order");
                continue;
            }
        };
        match look(state, &order, now).await {
            Ok(true) => fired += 1,
            Ok(false) => {}
            Err(e) => {
                warn!(order_id = %order.order_id, error = %e.message, "stop watch: stop not handled")
            }
        }
    }
    Ok(fired)
}

/// Decide for one stop and act. True when the stop fired.
async fn look(
    state: &AppState,
    order: &OrderAggregateState,
    now: DateTime<Utc>,
) -> Result<bool, ApiError> {
    let order_id = Uuid::parse_str(&order.order_id).map_err(|e| internal("bad order id", e))?;
    let instrument_id: i64 = order
        .instrument_id
        .parse()
        .map_err(|e| internal("bad instrument id", e))?;
    let trailing = order.trail_amount.is_some() || order.trail_percent.is_some();
    // A plain stop without a price cannot be judged.
    if order.stop_price.is_none() && !trailing {
        return Ok(false);
    }
    let Some(armed_at) = order.armed_at else {
        return Ok(false);
    };
    let quote = state.marks().get(instrument_id).map(|m| Quote {
        bid: m.bid,
        ask: m.ask,
        ts: m.ts,
    });
    let spec = StopSpec {
        side: order.side,
        stop_price: order.stop_price.unwrap_or(0.0),
        trail_amount: order.trail_amount,
        trail_percent: order.trail_percent,
        trail_ref: order.trail_ref,
        armed_at,
    };
    match decide(&spec, quote.as_ref(), now) {
        Decision::Hold => Ok(false),
        Decision::Move {
            stop_price,
            trail_ref,
        } => {
            move_stop(state, order_id, order.version, stop_price, trail_ref).await?;
            Ok(false)
        }
        Decision::Fire { at } => {
            let outcome = trigger_stop(state, order_id, at).await?;
            if outcome == TriggerOutcome::Unavailable {
                if crate::risk_watch::log_due(order_id, "venue_down") {
                    warn!(%order_id, "stop watch: no venue adapter; the stop stays armed");
                }
                return Ok(false);
            }
            info!(%order_id, ?outcome, "stop watch: stop fired");
            Ok(matches!(
                outcome,
                TriggerOutcome::Routed(_)
                    | TriggerOutcome::Canceled { .. }
                    | TriggerOutcome::Unsettled
            ))
        }
    }
}

/// Ratchets a trailing stop by one `stop_moved` event. It does nothing when the
/// order changed since the pass read it. False then.
async fn move_stop(
    state: &AppState,
    order_id: Uuid,
    version: i64,
    stop_price: f64,
    trail_ref: f64,
) -> Result<bool, ApiError> {
    let pool = state.pool().clone();
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| internal("failed to start transaction", e))?;
    let row = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS} FROM order_state WHERE order_id = $1 FOR UPDATE"
    ))
    .bind(order_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| internal("failed to load order state", e))?;
    let Some(row) = row else { return Ok(false) };
    let current = state_from_row(&row)?;
    if current.status != OrderStatus::Armed || !current.synthetic || current.version != version {
        return Ok(false);
    }
    let metadata = EventMetadata {
        event_id: Uuid::new_v4().to_string(),
        timestamp: Utc::now(),
        actor: ACTOR.to_string(),
        occurred_at: None,
    };
    let events = OrderAggregate::from_state(current.clone())
        .decide(
            OrderCommand::MoveStop(MoveStop {
                order_id: current.order_id.clone(),
                stop_price,
                trail_ref,
            }),
            metadata,
        )
        .map_err(map_rejection_to_api_error)?;
    let mut applied = OrderAggregate::from_state(current.clone());
    for event in &events {
        applied
            .apply(event)
            .map_err(|e| internal("failed to apply domain event", e))?;
    }
    let moved = applied
        .state
        .ok_or_else(|| internal("missing aggregate state after move", "no state"))?;
    sqlx::query("UPDATE order_state SET stop_price = $2, trail_ref = $3, version = $4, updated_at = now() WHERE order_id = $1 AND version = $5")
        .bind(order_id)
        .bind(moved.stop_price)
        .bind(moved.trail_ref)
        .bind(moved.version)
        .bind(version)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal("failed to update order state", e))?;
    let new_events = events
        .iter()
        .map(domain_event_to_new_event)
        .collect::<Result<Vec<_>, _>>()?;
    let appended = OrderEventStore::new(pool)
        .append_events_in_tx(&mut tx, order_id, version, &new_events)
        .await
        .map_err(|e| internal("failed to append order audit event", e))?;
    tx.commit()
        .await
        .map_err(|e| internal("failed to commit transaction", e))?;
    publish_appended(state.event_bus(), order_id, &new_events, &appended);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::order_entry::tests::{stop_request, synthetic_world, CountingVenue};
    use crate::order_entry::{cancel_checked, submit, Origin};
    use crate::risk_kill::{Actor, KillScope};
    use crate::strategies::test_support;
    use chrono::Duration as Span;
    use risk::TradingState;
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::Arc;

    #[test]
    fn stop_watch_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok(0)), Pass::Idle);
        assert_eq!(pass_of(Ok(3)), Pass::Done("3 stops fired".into()));
        assert_eq!(pass_of(Err("db down".to_string())), Pass::Failed("db down".into()));
    }

    struct World {
        state: AppState,
        me: AuthContext,
        pf: Uuid,
        inst: i64,
        venue: Arc<CountingVenue>,
    }

    async fn world(suffix: &str) -> World {
        let (state, me, pf, inst, venue) = synthetic_world(suffix).await;
        World {
            state,
            me,
            pf,
            inst,
            venue,
        }
    }

    /// Arms a sell stop at 100 (quantity `qty`). Returns its id.
    async fn arm(w: &World, qty: f64) -> Uuid {
        let req = stop_request(w.pf, w.inst, serde_json::json!({ "quantity": qty }));
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        id
    }

    async fn status(w: &World, id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap()
    }

    async fn trail_row(w: &World, id: Uuid) -> (Option<f64>, Option<f64>) {
        sqlx::query_as(
            "SELECT stop_price::float8, trail_ref::float8 FROM order_state WHERE order_id = $1",
        )
        .bind(id)
        .fetch_one(w.state.pool())
        .await
        .unwrap()
    }

    fn sent(w: &World) -> usize {
        w.venue.0.load(SeqCst) % 100
    }

    /// A second process over the same database: new state, new mark store, same venue.
    fn restarted(w: &World) -> AppState {
        let state = test_support::state(w.state.pool().clone());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", w.venue.clone());
        state.swap_registry(registry);
        state
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pass_fires_a_sell_stop_on_a_fresh_bid_and_routes_a_market_order() {
        let w = world("SW1").await;
        let id = arm(&w, 1.0).await;
        w.state.marks().set_at(w.inst, 95.0, 96.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 1);
        assert_eq!(status(&w, id).await, "routed");
        assert_eq!(
            (sent(&w), w.venue.1.lock().unwrap().clone()),
            (1, vec!["market".to_string()])
        );
        let kinds: Vec<String> = sqlx::query_scalar(
            "SELECT event_type FROM order_event WHERE order_id = $1 ORDER BY version",
        )
        .bind(id)
        .fetch_all(w.state.pool())
        .await
        .unwrap();
        assert_eq!(
            kinds,
            [
                "order_submitted",
                "stop_armed",
                "stop_triggered",
                "order_routed"
            ]
        );
        // Nothing left to fire.
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_mark_above_the_stop_holds() {
        let w = world("SW2").await;
        let id = arm(&w, 1.0).await;
        w.state.marks().set_at(w.inst, 101.0, 102.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("armed", 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_triggered_stop_gets_a_new_arrival_price() {
        let w = world("SW20").await;
        let ts = Utc::now() - Span::seconds(1);
        w.state.marks().set_at(w.inst, 109.0, 111.0, ts);
        let id = arm(&w, 1.0).await;
        let at_placement: Option<f64> = sqlx::query_scalar("SELECT arrival_px::float8 FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(at_placement, Some(110.0));
        let at_trigger = Utc::now() - Span::seconds(1);
        w.state.marks().set_at(w.inst, 89.0, 91.0, at_trigger);
        trigger_stop(&w.state, id, 90.0).await.unwrap();
        let (px, at): (Option<f64>, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as("SELECT arrival_px::float8, arrival_at FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap();
        // the mid of the quote at the trigger, with the quote time
        assert_eq!(px, Some(90.0));
        assert_eq!(at.unwrap().timestamp_micros(), at_trigger.timestamp_micros());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trigger_twice_routes_once() {
        let w = world("SW3").await;
        let id = arm(&w, 1.0).await;
        let (a, b) = tokio::join!(
            trigger_stop(&w.state, id, 90.0),
            trigger_stop(&w.state, id, 90.0)
        );
        let mut outcomes = vec![a.unwrap(), b.unwrap()];
        outcomes.sort_by_key(|o| matches!(o, TriggerOutcome::AlreadyDone));
        assert_eq!(
            outcomes,
            [TriggerOutcome::Routed(id), TriggerOutcome::AlreadyDone]
        );
        assert_eq!(sent(&w), 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trigger_loses_to_a_cancel() {
        let w = world("SW4").await;
        let id = arm(&w, 1.0).await;
        cancel_checked(&w.state, &w.me, id, None).await.unwrap();
        assert_eq!(
            trigger_stop(&w.state, id, 90.0).await.unwrap(),
            TriggerOutcome::AlreadyDone
        );
        assert_eq!(
            (status(&w, id).await.as_str(), w.venue.0.load(SeqCst)),
            ("canceled", 0)
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_cancel_racing_a_trigger_never_sends_twice() {
        for round in 0..5 {
            let w = world(&format!("SWC{round}")).await;
            let id = arm(&w, 1.0).await;
            let (cancel, trigger) = tokio::join!(
                cancel_checked(&w.state, &w.me, id, None),
                trigger_stop(&w.state, id, 90.0)
            );
            let trigger = trigger.unwrap();
            if sent(&w) == 0 {
                assert_eq!(status(&w, id).await, "canceled");
                assert_eq!(trigger, TriggerOutcome::AlreadyDone);
            } else {
                assert_eq!((sent(&w), trigger), (1, TriggerOutcome::Routed(id)));
            }
            drop(cancel);
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_kill_racing_a_trigger_never_sends_twice() {
        for round in 0..5 {
            let w = world(&format!("SWK{round}")).await;
            let id = arm(&w, 1.0).await;
            let admin = Actor {
                principal_id: w.me.principal_id,
                is_admin: true,
            };
            let (kill, trigger) = tokio::join!(
                crate::risk_kill::kill(&w.state, &admin, KillScope::All, false),
                trigger_stop(&w.state, id, 90.0)
            );
            kill.unwrap();
            let trigger = trigger.unwrap();
            assert!(sent(&w) <= 1);
            if sent(&w) == 0 {
                assert_eq!(status(&w, id).await, "canceled");
            } else {
                assert_eq!(trigger, TriggerOutcome::Routed(id));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trigger_into_halted_portfolio_cancels_with_reason() {
        let w = world("SW5").await;
        let id = arm(&w, 1.0).await;
        crate::risk_kill::tighten(&w.state, w.pf, TradingState::Halted, "pm")
            .await
            .unwrap();
        let outcome = trigger_stop(&w.state, id, 90.0).await.unwrap();
        let TriggerOutcome::Canceled { reason } = outcome else {
            panic!("{outcome:?}")
        };
        assert!(
            reason.starts_with("stop not sent:") && reason.contains("halted"),
            "{reason}"
        );
        assert_eq!(
            (status(&w, id).await.as_str(), w.venue.0.load(SeqCst)),
            ("canceled", 0)
        );
        let shown: String = sqlx::query_scalar("SELECT payload_json::text FROM order_event WHERE order_id = $1 AND event_type = 'order_canceled'")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert!(shown.contains("stop not sent"), "{shown}");
        assert_eq!(
            stop_alerts(&w).await,
            [("STOP_NOT_SENT".to_string(), format!("stop_not_sent:{id}"))]
        );
    }

    async fn stop_alerts(w: &World) -> Vec<(String, String)> {
        sqlx::query_as("SELECT kind, dedupe_key FROM alert")
            .fetch_all(w.state.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trigger_in_reducing_allows_a_reducing_stop() {
        let w = world("SW6").await;
        // The stop closes the whole position. It must not count against itself.
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 10, 100, 0)")
            .bind(w.pf)
            .bind(w.inst.to_string())
            .execute(w.state.pool())
            .await
            .unwrap();
        let id = arm(&w, 10.0).await;
        crate::risk_kill::tighten(&w.state, w.pf, TradingState::Reducing, "pm")
            .await
            .unwrap();
        assert_eq!(
            trigger_stop(&w.state, id, 90.0).await.unwrap(),
            TriggerOutcome::Routed(id)
        );
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("routed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trigger_in_reducing_cancels_a_stop_that_raises_exposure() {
        let w = world("SW7").await;
        // A sell stop with no position would open a short.
        let id = arm(&w, 1.0).await;
        crate::risk_kill::tighten(&w.state, w.pf, TradingState::Reducing, "pm")
            .await
            .unwrap();
        let outcome = trigger_stop(&w.state, id, 90.0).await.unwrap();
        assert!(
            matches!(outcome, TriggerOutcome::Canceled { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            (status(&w, id).await.as_str(), w.venue.0.load(SeqCst)),
            ("canceled", 0)
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn armed_stop_fires_after_restart() {
        let w = world("SW8").await;
        let id = arm(&w, 1.0).await;
        let after = restarted(&w);
        after.marks().set_at(w.inst, 95.0, 96.0, Utc::now());
        assert_eq!(pass(&after, Utc::now()).await.unwrap(), 1);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("routed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn armed_stop_does_not_fire_until_a_fresh_mark_after_restart() {
        let w = world("SW9").await;
        let id = arm(&w, 1.0).await;
        // The old process saw a crossing mark. The new one has none.
        w.state.marks().set_at(w.inst, 95.0, 96.0, Utc::now());
        let after = restarted(&w);
        assert_eq!(pass(&after, Utc::now()).await.unwrap(), 0);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("armed", 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn triggered_stop_is_not_rearmed_after_restart() {
        let w = world("SW10").await;
        let id = arm(&w, 1.0).await;
        w.state.marks().set_at(w.inst, 95.0, 96.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 1);
        let after = restarted(&w);
        after.marks().set_at(w.inst, 95.0, 96.0, Utc::now());
        assert_eq!(pass(&after, Utc::now()).await.unwrap(), 0);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("routed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pass_ratchets_a_trailing_sell_and_writes_one_stop_moved_event() {
        let w = world("SW11").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, Utc::now());
        let req = stop_request(
            w.pf,
            w.inst,
            serde_json::json!({"order_type": "trailing_stop", "stop_price": null, "trail_amount": 5.0}),
        );
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        // The placement mark is older than the arming: nothing moves, the stop price stays NULL.
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
        assert_eq!(trail_row(&w, id).await, (None, None));
        w.state.marks().set_at(w.inst, 110.0, 111.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
        assert_eq!(trail_row(&w, id).await, (Some(105.0), Some(110.0)));
        // The same mark again: no second event.
        pass(&w.state, Utc::now()).await.unwrap();
        let moves: Vec<String> = sqlx::query_scalar("SELECT payload_json::text FROM order_event WHERE order_id = $1 AND event_type = 'stop_moved'")
            .bind(id)
            .fetch_all(w.state.pool())
            .await
            .unwrap();
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert!(
            moves[0].contains("\"new\": 105") && moves[0].contains("\"trail_ref\": 110"),
            "{moves:?}"
        );
        assert_eq!(status(&w, id).await, "armed");
        // The bid falls through the new stop: it fires.
        w.state.marks().set_at(w.inst, 104.0, 105.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 1);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("routed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stale_mark_fires_nothing() {
        let w = world("SW12").await;
        let id = arm(&w, 1.0).await;
        let ts = Utc::now();
        w.state.marks().set_at(w.inst, 90.0, 91.0, ts);
        // 31 s later the same mark is too old.
        assert_eq!(pass(&w.state, ts + Span::seconds(31)).await.unwrap(), 0);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("armed", 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_one_sided_or_pre_arming_mark_fires_nothing() {
        let w = world("SW13").await;
        let id = arm(&w, 1.0).await;
        // No bid.
        w.state.marks().set_at(w.inst, 0.0, 91.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
        // A mark from before the stop was armed.
        w.state
            .marks()
            .set_at(w.inst, 90.0, 91.0, Utc::now() - Span::seconds(10));
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("armed", 0));
    }

    /// A venue whose answer is lost on the way back.
    struct LostAnswer;

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for LostAnswer {
        async fn submit_order(
            &self,
            _: &gateway::adapter::BrokerOrderRequest,
        ) -> Result<gateway::adapter::BrokerOrderResponse, gateway::adapter::BrokerError> {
            Err(gateway::adapter::BrokerError::Network(
                "connection reset".into(),
            ))
        }
        async fn cancel_order(
            &self,
            _: &str,
            _: &str,
        ) -> Result<(), gateway::adapter::BrokerError> {
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stop_stays_armed_while_the_venue_has_no_adapter() {
        let w = world("SW14").await;
        let id = arm(&w, 1.0).await;
        w.state
            .swap_registry(gateway::adapter::BrokerRegistry::new());
        assert_eq!(
            trigger_stop(&w.state, id, 90.0).await.unwrap(),
            TriggerOutcome::Unavailable
        );
        w.state.marks().set_at(w.inst, 95.0, 96.0, Utc::now());
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 0);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("armed", 0));
        let kinds: i64 = sqlx::query_scalar("SELECT count(*) FROM order_event WHERE order_id = $1 AND event_type = 'stop_triggered'")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!(kinds, 0);
        // The venue comes back: the next pass sends it.
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", w.venue.clone());
        w.state.swap_registry(registry);
        assert_eq!(pass(&w.state, Utc::now()).await.unwrap(), 1);
        assert_eq!((status(&w, id).await.as_str(), sent(&w)), ("routed", 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unconfirmed_send_stays_submitted_and_raises_one_alert() {
        let w = world("SW15").await;
        let id = arm(&w, 1.0).await;
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", Arc::new(LostAnswer));
        w.state.swap_registry(registry);
        assert_eq!(
            trigger_stop(&w.state, id, 90.0).await.unwrap(),
            TriggerOutcome::Unsettled
        );
        assert_eq!(status(&w, id).await, "submitted");
        let alerts: Vec<(String, String)> = sqlx::query_as("SELECT kind, dedupe_key FROM alert")
            .fetch_all(w.state.pool())
            .await
            .unwrap();
        assert_eq!(
            alerts,
            [("STOP_NOT_SENT".to_string(), format!("stop_not_sent:{id}"))]
        );
        // A second look finds nothing armed and raises nothing.
        assert_eq!(
            trigger_stop(&w.state, id, 90.0).await.unwrap(),
            TriggerOutcome::AlreadyDone
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stop_with_no_tradeable_mapping_is_canceled_with_a_reason() {
        let w = world("SW16").await;
        let id = arm(&w, 1.0).await;
        sqlx::query("UPDATE broker_instrument SET is_tradeable = false WHERE instrument_id = $1")
            .bind(w.inst)
            .execute(w.state.pool())
            .await
            .unwrap();
        let outcome = trigger_stop(&w.state, id, 90.0).await.unwrap();
        let TriggerOutcome::Canceled { reason } = outcome else {
            panic!("{outcome:?}")
        };
        assert!(reason.contains("no tradeable mapping"), "{reason}");
        assert_eq!(
            (status(&w, id).await.as_str(), w.venue.0.load(SeqCst)),
            ("canceled", 0)
        );
        assert_eq!(
            stop_alerts(&w).await,
            [("STOP_NOT_SENT".to_string(), format!("stop_not_sent:{id}"))]
        );
    }
}
