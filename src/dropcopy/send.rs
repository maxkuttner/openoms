//! Sends the drop copy queue over the FIX acceptor.
//!
//! A row leaves the queue only after the session took its report, so a report
//! can go out twice but never none. Rows go oldest first (`global_position`).

use chrono::{DateTime, Utc};
use gateway::fix_acceptor::{ClientReport, ExecType, SessionKey, Side};
use sqlx::{PgPool, Row};
use tracing::{error, warn};
use uuid::Uuid;

use super::store;
use crate::app_state::AppState;
use crate::strategies::session::{exec_for, fill_of};

/// Most rows read in one query.
pub(crate) const BATCH: i64 = 500;

/// What a report needs of the order as it stands.
pub struct OrderFacts {
    pub order_id: Uuid,
    pub cl_ord_id: String,
    pub symbol: String,
    pub account: Option<String>,
    pub sell: bool,
    pub original_qty: f64,
    pub cum_qty: f64,
    pub leaves_qty: f64,
    pub avg_px: f64,
}

/// What a report needs of the event.
pub struct EventFacts {
    pub position: i64,
    pub event_type: String,
    pub payload: serde_json::Value,
    pub at: DateTime<Utc>,
}

/// The first value of `key` anywhere in the payload.
fn find<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match v {
        serde_json::Value::Object(map) => map.get(key).or_else(|| map.values().find_map(|x| find(x, key))),
        _ => None,
    }
}

fn number(v: &serde_json::Value, key: &str) -> Option<f64> {
    find(v, key).and_then(|x| x.as_f64())
}

fn text(v: &serde_json::Value, key: &str) -> Option<String> {
    find(v, key).and_then(|x| x.as_str()).map(str::to_string)
}

/// The report for one event; `None` for an event a drop copy is not told about.
/// A Trade report takes its quantities from the event, the others from the order.
pub fn build(order: &OrderFacts, event: &EventFacts) -> Option<ClientReport> {
    let (exec_type, ord_status) = exec_for(&event.event_type)?;
    let p = &event.payload;
    let trade = exec_type == ExecType::Trade;
    let (exec_id, last, cum_qty, leaves_qty, avg_px) = if trade {
        (
            text(p, "execution_id").unwrap_or_else(|| event.position.to_string()),
            fill_of(p),
            number(p, "cum_qty").unwrap_or(order.cum_qty),
            number(p, "leaves_qty").unwrap_or(order.leaves_qty),
            number(p, "avg_px").unwrap_or(order.avg_px),
        )
    } else {
        (event.position.to_string(), None, order.cum_qty, order.leaves_qty, order.avg_px)
    };
    Some(ClientReport::Exec {
        cl_ord_id: order.cl_ord_id.clone(),
        order_id: order.order_id.to_string(),
        exec_id,
        exec_type,
        ord_status,
        symbol: order.symbol.clone(),
        side: if order.sell { Side::Sell } else { Side::Buy },
        order_qty: order.original_qty,
        cum_qty,
        leaves_qty,
        avg_px,
        last_qty: last.map(|(q, _)| q),
        last_px: last.map(|(_, px)| px),
        text: text(p, "reason"),
        account: order.account.clone(),
        transact_time: Some(event.at),
    })
}

/// The report for a stored event, for an order of any origin.
pub async fn report_for(pool: &PgPool, order_id: Uuid, global_position: i64, event_type: &str) -> Result<Option<ClientReport>, sqlx::Error> {
    if exec_for(event_type).is_none() {
        return Ok(None);
    }
    let Some(order) = order_facts(pool, order_id).await? else { return Ok(None) };
    let row = sqlx::query(
        "SELECT payload_json, COALESCE(occurred_at, created_at AT TIME ZONE 'UTC') AS at FROM order_event WHERE global_position = $1",
    )
    .bind(global_position)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let event = EventFacts { position: global_position, event_type: event_type.to_string(), payload: row.get("payload_json"), at: row.get("at") };
    Ok(build(&order, &event))
}

async fn order_facts(pool: &PgPool, order_id: Uuid) -> Result<Option<OrderFacts>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT COALESCE(o.fix_cl_ord_id, o.client_order_id) AS cl_ord_id, o.side, \
                COALESCE(bi.broker_symbol, o.instrument_id) AS symbol, a.code AS account, \
                o.original_qty::double precision AS original_qty, o.cum_qty::double precision AS cum_qty, \
                o.leaves_qty::double precision AS leaves_qty, o.avg_px::double precision AS avg_px \
         FROM order_state o \
         LEFT JOIN broker_connection bc ON bc.code = o.broker_connection_code \
         LEFT JOIN broker_instrument bi ON bi.instrument_id::text = o.instrument_id AND bi.broker_code = bc.broker_code \
         LEFT JOIN account a ON a.id = o.account_id \
         WHERE o.order_id = $1 LIMIT 1",
    )
    .bind(order_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| OrderFacts {
        order_id,
        cl_ord_id: row.get("cl_ord_id"),
        symbol: row.get("symbol"),
        account: row.get("account"),
        sell: row.get::<String, _>("side") == "sell",
        original_qty: row.get("original_qty"),
        cum_qty: row.get("cum_qty"),
        leaves_qty: row.get("leaves_qty"),
        avg_px: row.get::<Option<f64>, _>("avg_px").unwrap_or(0.0),
    }))
}

/// Send the session every report it is owed.
pub async fn replay(state: &AppState, code: &str) {
    replay_with(state, code, |key, report| state.fix_sessions().send(key, report)).await
}

/// `replay` with the send as a parameter. One run per code at a time, so each
/// report goes out in order and once per run.
pub(crate) async fn replay_with(state: &AppState, code: &str, send: impl Fn(&SessionKey, ClientReport) -> bool) {
    let lock = state.fix_sessions().delivery_lock(&format!("dropcopy:{code}"));
    let _held = lock.lock().await;
    if let Err(e) = drain(state, code, &send).await {
        error!(%code, error = %e, "drop copy: sending failed; the rest is sent at the next logon");
    }
}

async fn drain(state: &AppState, code: &str, send: &impl Fn(&SessionKey, ClientReport) -> bool) -> Result<(), sqlx::Error> {
    let pool = state.pool();
    loop {
        // A session that is gone or off has nothing to receive.
        let Some(session) = store::get(pool, code).await? else { return Ok(()) };
        if !session.enabled {
            let mut conn = pool.acquire().await?;
            return store::clear_queue(&mut conn, code).await;
        }
        let rows = sqlx::query_as::<_, (i64, Uuid, String)>(
            "SELECT q.global_position, e.order_id, e.event_type FROM drop_copy_queue q \
             JOIN order_event e ON e.global_position = q.global_position \
             WHERE q.drop_copy_code = $1 ORDER BY q.global_position LIMIT $2",
        )
        .bind(code)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        let key = store::session_key(&session);
        for (position, order_id, event_type) in rows {
            if !state.fix_sessions().is_drop_copy_live(code) {
                return Ok(());
            }
            let sent = match report_for(pool, order_id, position, &event_type).await? {
                Some(report) => send(&key, report),
                None => true,
            };
            if !sent {
                return Ok(());
            }
            // The line may have dropped during the send: keep the row, send it again.
            if !state.fix_sessions().is_drop_copy_live(code) {
                return Ok(());
            }
            sqlx::query("DELETE FROM drop_copy_queue WHERE drop_copy_code = $1 AND global_position = $2")
                .bind(code)
                .bind(position)
                .execute(pool)
                .await?;
        }
    }
}

/// Start a replay for each of `codes`; one session never waits for another.
fn spawn_replays(state: &AppState, codes: Vec<String>) {
    for code in codes {
        let state = state.clone();
        tokio::spawn(async move { replay(&state, &code).await });
    }
}

/// Send each execution to the logged-on drop copies as it commits. A lagged
/// lane replays for every live session, as strategies do.
pub async fn report_loop(state: AppState) {
    use crate::event_bus::OrderLaneEvent;
    use tokio::sync::broadcast::error::RecvError;
    let mut lane = state.event_bus().subscribe_order();
    loop {
        match lane.recv().await {
            Ok(OrderLaneEvent::Appended { event_type, .. }) => {
                if exec_for(&event_type).is_none() {
                    continue;
                }
                let live = state.fix_sessions().live_drop_copies();
                if live.is_empty() {
                    continue;
                }
                let queued = sqlx::query_scalar("SELECT DISTINCT drop_copy_code FROM drop_copy_queue WHERE drop_copy_code = ANY($1)")
                    .bind(&live)
                    .fetch_all(state.pool())
                    .await;
                match queued {
                    Ok(codes) => spawn_replays(&state, codes),
                    Err(e) => error!(error = %e, "drop copy: could not read the queue"),
                }
            }
            Ok(OrderLaneEvent::PositionChanged { .. }) => {}
            Err(RecvError::Lagged(skipped)) => {
                warn!(skipped, "drop copy: order lane lagged; replaying for every live session");
                spawn_replays(&state, state.fix_sessions().live_drop_copies());
            }
            Err(RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::dropcopy::store::{self, DropCopy};
    use crate::dropcopy::test_support::*;
    use crate::event_bus::{OrderLaneEvent, ORDER_LANE_CAPACITY};
    use crate::strategies::test_support::{dev_pool, portfolio, state};

    fn facts() -> OrderFacts {
        OrderFacts {
            order_id: Uuid::nil(),
            cl_ord_id: "c1".into(),
            symbol: "BTCUSDT".into(),
            account: Some("ACC-1".into()),
            sell: false,
            original_qty: 3.0,
            cum_qty: 3.0,
            leaves_qty: 0.0,
            avg_px: 11.0,
        }
    }

    fn at() -> DateTime<Utc> {
        "2026-12-08T09:05:07.042Z".parse().unwrap()
    }

    fn event(kind: &str, position: i64, payload: serde_json::Value) -> EventFacts {
        EventFacts { position, event_type: kind.into(), payload, at: at() }
    }

    fn exec(r: Option<ClientReport>) -> (String, f64, f64, Option<f64>, Option<f64>, f64) {
        match r.unwrap() {
            ClientReport::Exec { exec_id, cum_qty, leaves_qty, last_qty, last_px, avg_px, .. } => (exec_id, cum_qty, avg_px, last_qty, last_px, leaves_qty),
            other => panic!("not an exec: {other:?}"),
        }
    }

    #[test]
    fn a_trade_report_uses_the_payload_values() {
        let order = facts(); // the order as it ends: 3 filled at 11
        let partial = event("order_partially_filled", 7, super::super::test_support::fill("x1", 1.0, 10.0, 1.0, 2.0, 10.0));
        let last = event("order_filled", 9, super::super::test_support::fill("x2", 2.0, 11.5, 3.0, 0.0, 11.0));
        assert_eq!(exec(build(&order, &partial)), ("x1".into(), 1.0, 10.0, Some(1.0), Some(10.0), 2.0));
        assert_eq!(exec(build(&order, &last)), ("x2".into(), 3.0, 11.0, Some(2.0), Some(11.5), 0.0));
        // No execution id in the payload: the position stands in.
        let bare = event("order_filled", 12, serde_json::json!({ "fill_qty": 1.0, "fill_price": 5.0 }));
        assert_eq!(exec(build(&order, &bare)).0, "12");
    }

    #[test]
    fn a_non_fix_order_is_reported_with_its_client_order_id() {
        let mut order = facts();
        order.cl_ord_id = "api-order-1".into();
        match build(&order, &event("order_routed", 3, serde_json::json!({}))).unwrap() {
            ClientReport::Exec { cl_ord_id, exec_type, cum_qty, .. } => {
                assert_eq!((cl_ord_id.as_str(), exec_type, cum_qty), ("api-order-1", ExecType::New, 3.0));
            }
            other => panic!("{other:?}"),
        }
        assert!(build(&order, &event("order_submitted", 4, serde_json::json!({}))).is_none());
        assert!(build(&order, &event("cancel_rejected", 5, serde_json::json!({}))).is_none());
    }

    #[test]
    fn a_report_has_account_and_transact_time() {
        let r = build(&facts(), &event("order_canceled", 3, serde_json::json!({ "payload": { "reason": "user" } }))).unwrap();
        match r {
            ClientReport::Exec { account, transact_time, text, last_qty, .. } => {
                assert_eq!(account.as_deref(), Some("ACC-1"));
                assert_eq!(transact_time, Some(at()));
                assert_eq!(text.as_deref(), Some("user"));
                assert_eq!(last_qty, None);
            }
            other => panic!("{other:?}"),
        }
    }

    async fn world() -> (sqlx::PgPool, crate::app_state::AppState) {
        let pool = dev_pool().await;
        let state = state(pool.clone());
        (pool, state)
    }

    fn live(state: &crate::app_state::AppState, d: &DropCopy) {
        state.fix_sessions().drop_copy_logged_on(&store::session_key(d), &d.code);
    }

    async fn gone(pool: &sqlx::PgPool, code: &str) {
        let _ = store::delete(pool, code).await;
    }

    /// Wait until the queue of `code` is empty.
    async fn drained(pool: &sqlx::PgPool, code: &str) -> bool {
        for _ in 0..50 {
            if queued(pool, code).await.is_empty() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// Three events of one order: routed, a partial fill and the fill.
    async fn three(pool: &sqlx::PgPool, order: Uuid) -> Vec<i64> {
        vec![
            event_row(pool, order, 1, "order_routed", serde_json::json!({})).await,
            event_row(pool, order, 2, "order_partially_filled", fill("x1", 1.0, 10.0, 1.0, 2.0, 10.0)).await,
            event_row(pool, order, 3, "order_filled", fill("x2", 2.0, 11.5, 3.0, 0.0, 11.0)).await,
        ]
    }

    use crate::dropcopy::test_support::event as event_row;

    fn tag(m: &str, t: &str) -> Option<String> {
        m.split('|').find_map(|f| f.strip_prefix(&format!("{t}=")).map(str::to_string))
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn an_offline_downstream_gets_the_backlog_at_logon() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        let positions = three(&pool, o).await;
        assert_eq!(queued(&pool, &d.code).await, positions);

        serve(&state, &pool, &[&d]).await;
        let port = start_acceptor(&state);
        let mut down = Downstream::connect(port, &d.sender_comp_id, "pw");
        assert!(down.logged_on(5).await);
        let mut ids = Vec::new();
        for _ in 0..3 {
            let m = down.next_app(5).await.expect("a report");
            assert!(m.contains("|35=8|"), "{m}");
            assert!(tag(&m, "1").is_some_and(|a| a.starts_with("strategy-test-")), "tag 1: {m}");
            assert!(tag(&m, "60").is_some(), "tag 60: {m}");
            assert!(tag(&m, "55").is_some_and(|s| !s.is_empty()), "symbol: {m}");
            ids.push(tag(&m, "17").unwrap());
        }
        assert_eq!(ids, [positions[0].to_string(), "x1".into(), "x2".into()]);
        assert!(drained(&pool, &d.code).await);
        down.stop();
        state.fix_sessions().stop();
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn queue_rows_are_sent_in_order_and_deleted_after_the_send() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        let positions = three(&pool, o).await;
        live(&state, &d);

        // The first send fails: the row stays, and so does everything behind it.
        let tries = Mutex::new(0);
        replay_with(&state, &d.code, |_, _| {
            *tries.lock().unwrap() += 1;
            false
        })
        .await;
        assert_eq!((*tries.lock().unwrap(), queued(&pool, &d.code).await), (1, positions.clone()));

        // The next run sends from the oldest row on.
        let sent = Mutex::new(Vec::new());
        replay_with(&state, &d.code, |_, r| {
            if let ClientReport::Exec { exec_id, .. } = r {
                sent.lock().unwrap().push(exec_id);
            }
            true
        })
        .await;
        assert_eq!(*sent.lock().unwrap(), [positions[0].to_string(), "x1".into(), "x2".into()]);
        assert!(queued(&pool, &d.code).await.is_empty());
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_failed_send_midway_keeps_the_rest() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        let positions = three(&pool, o).await;
        live(&state, &d);
        let n = Mutex::new(0);
        replay_with(&state, &d.code, |_, _| {
            *n.lock().unwrap() += 1;
            *n.lock().unwrap() <= 1
        })
        .await;
        assert_eq!(queued(&pool, &d.code).await, positions[1..]);
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_disabled_session_has_its_rows_skipped_and_deleted() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        three(&pool, o).await;
        live(&state, &d);
        sqlx::query("UPDATE drop_copy SET enabled = false WHERE code = $1").bind(&d.code).execute(&pool).await.unwrap();
        let calls = Mutex::new(0);
        replay_with(&state, &d.code, |_, _| {
            *calls.lock().unwrap() += 1;
            true
        })
        .await;
        assert_eq!(*calls.lock().unwrap(), 0);
        assert!(queued(&pool, &d.code).await.is_empty());
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn one_sessions_backlog_does_not_block_others() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let (a, b) = (session(&pool, &[p]).await, session(&pool, &[p]).await);
        let o = order(&pool, p, "API").await;
        let positions = three(&pool, o).await;
        live(&state, &a);
        live(&state, &b);
        // A's line is stuck; B's replay still runs to the end.
        replay_with(&state, &a.code, |_, _| false).await;
        replay_with(&state, &b.code, |_, _| true).await;
        assert_eq!(queued(&pool, &a.code).await, positions);
        assert!(queued(&pool, &b.code).await.is_empty());
        // Even while A's run holds its lock.
        let held = state.fix_sessions().delivery_lock(&format!("dropcopy:{}", a.code));
        let _guard = held.lock().await;
        let o2 = order(&pool, p, "API").await;
        let more = event_row(&pool, o2, 1, "order_routed", serde_json::json!({})).await;
        tokio::time::timeout(Duration::from_secs(5), replay_with(&state, &b.code, |_, _| true)).await.unwrap();
        assert!(!queued(&pool, &b.code).await.contains(&more));
        gone(&pool, &a.code).await;
        gone(&pool, &b.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_big_backlog_is_sent_in_batches_in_order() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        let total = BATCH * 2 + 100;
        sqlx::query(
            "INSERT INTO order_event (order_id, version, event_id, event_type, payload_json) \
             SELECT $1, g, gen_random_uuid(), 'order_canceled', '{}' FROM generate_series(1, $2::int) g",
        )
        .bind(o)
        .bind(total)
        .execute(&pool)
        .await
        .unwrap();
        live(&state, &d);
        let sent = Mutex::new(Vec::new());
        replay_with(&state, &d.code, |_, r| {
            if let ClientReport::Exec { exec_id, .. } = r {
                sent.lock().unwrap().push(exec_id.parse::<i64>().unwrap());
            }
            true
        })
        .await;
        let sent = sent.into_inner().unwrap();
        assert_eq!(sent.len() as i64, total);
        assert!(sent.windows(2).all(|w| w[0] < w[1]));
        assert!(queued(&pool, &d.code).await.is_empty());
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_downstream_order_is_a_business_reject() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        serve(&state, &pool, &[&d]).await;
        let port = start_acceptor(&state);
        let mut down = Downstream::connect(port, &d.sender_comp_id, "pw");
        assert!(down.logged_on(5).await);
        down.send_order();
        let m = down.next_app(5).await.expect("a reject");
        assert!(m.contains("|35=j|") && m.contains("drop copy accepts no orders"), "{m}");
        assert_eq!(tag(&m, "372").as_deref(), Some("D"));
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE client_order_id = 'dc-order' OR fix_cl_ord_id = 'dc-order'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
        down.stop();
        state.fix_sessions().stop();
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_wrong_password_is_refused() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let (a_session, good) = (session(&pool, &[p]).await, session(&pool, &[p]).await);
        serve(&state, &pool, &[&a_session, &good]).await;
        let port = start_acceptor(&state);
        let mut a = Downstream::connect(port, &a_session.sender_comp_id, "nope");
        let mut c = Downstream::connect(port, &good.sender_comp_id, "pw");
        assert!(c.logged_on(5).await, "the right password logs on");
        assert!(!a.logged_on(2).await, "a wrong password logged on");
        // `connected` tells the truth.
        let rows = crate::dropcopy::api::rows(&state, vec![a_session.clone(), good.clone()]).await.unwrap();
        assert_eq!((rows[0].connected, rows[1].connected), (false, true));
        a.stop();
        c.stop();
        state.fix_sessions().stop();
        for d in [&a_session, &good] {
            gone(&pool, &d.code).await;
        }
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_session_sees_only_its_portfolios() {
        let (pool, state) = world().await;
        let (p1, p2) = (portfolio(&pool).await, portfolio(&pool).await);
        let (d1, d2) = (session(&pool, &[p1]).await, session(&pool, &[p2]).await);
        let (o1, o2) = (order(&pool, p1, "API").await, order(&pool, p2, "FIX").await);
        event_row(&pool, o1, 1, "order_routed", serde_json::json!({})).await;
        event_row(&pool, o2, 1, "order_routed", serde_json::json!({})).await;
        serve(&state, &pool, &[&d1, &d2]).await;
        let port = start_acceptor(&state);
        let mut a = Downstream::connect(port, &d1.sender_comp_id, "pw");
        let mut b = Downstream::connect(port, &d2.sender_comp_id, "pw");
        let ma = a.next_app(5).await.expect("report for 1");
        let mb = b.next_app(5).await.expect("report for 2");
        assert_eq!(tag(&ma, "37"), Some(o1.to_string()));
        assert_eq!(tag(&mb, "37"), Some(o2.to_string()));
        assert!(a.next_app(1).await.is_none() && b.next_app(1).await.is_none());
        a.stop();
        b.stop();
        state.fix_sessions().stop();
        gone(&pool, &d1.code).await;
        gone(&pool, &d2.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_strategy_session_still_works_beside_a_drop_copy() {
        use crate::strategies::test_support::{drop_orders, drop_strategy, seed_strategy};
        let (pool, state) = world().await;
        let code = seed_strategy(&pool).await;
        sqlx::query("UPDATE strategy SET fix_password_hash = $2 WHERE code = $1")
            .bind(&code)
            .bind(crate::strategies::hash_fix_password("pw"))
            .execute(&pool)
            .await
            .unwrap();
        state.strategies().reload(&pool).await.unwrap();
        let strategy = state.strategies().by_code(&code).unwrap();
        state.strategies().replace(vec![strategy.clone()]);
        let d = session(&pool, &[strategy.portfolio_id]).await;
        serve(&state, &pool, &[&d]).await;
        let port = start_acceptor(&state);
        let mut s = Downstream::connect(port, &code, "pw");
        let mut c = Downstream::connect(port, &d.sender_comp_id, "pw");
        assert!(s.logged_on(5).await && c.logged_on(5).await);

        let o = order(&pool, strategy.portfolio_id, "FIX").await;
        let pos = event_row(&pool, o, 1, "order_filled", fill("x9", 3.0, 11.0, 3.0, 0.0, 11.0)).await;
        state.event_bus().publish_order(OrderLaneEvent::Appended { order_id: o, global_position: pos, event_type: "order_filled".into() });
        let for_strategy = s.next_app(5).await.expect("the strategy's report");
        let for_copy = c.next_app(5).await.expect("the copy");
        assert!(for_strategy.contains("|35=8|") && tag(&for_strategy, "1").is_none(), "{for_strategy}");
        assert!(for_copy.contains("|35=8|") && tag(&for_copy, "1").is_some(), "{for_copy}");
        s.stop();
        c.stop();
        state.fix_sessions().stop();
        gone(&pool, &d.code).await;
        drop_orders(&pool, &code).await;
        drop_strategy(&pool, &code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_restart_after_a_create_keeps_the_queue() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        let positions = three(&pool, o).await;
        serve(&state, &pool, &[&d]).await;
        let port = start_acceptor(&state);

        // A second session is created: the acceptor restarts, the queue stays.
        let other = session(&pool, &[p]).await;
        serve(&state, &pool, &[&d, &other]).await;
        let s = state.clone();
        tokio::task::spawn_blocking(move || s.fix_sessions().restart(&s)).await.unwrap().unwrap();
        assert!(queued(&pool, &d.code).await.starts_with(&positions));

        let mut down = Downstream::connect(port, &d.sender_comp_id, "pw");
        for _ in 0..3 {
            assert!(down.next_app(5).await.is_some());
        }
        assert!(drained(&pool, &d.code).await);
        down.stop();
        state.fix_sessions().stop();
        gone(&pool, &d.code).await;
        gone(&pool, &other.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn replay_range_requeues_once() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        let o = order(&pool, p, "API").await;
        three(&pool, o).await;
        live(&state, &d);
        replay_with(&state, &d.code, |_, _| true).await;
        assert!(queued(&pool, &d.code).await.is_empty());

        let (from, to) = (Utc::now() - chrono::Duration::hours(1), Utc::now() + chrono::Duration::hours(1));
        assert_eq!(store::requeue(&pool, &d.code, from, to, 100).await.unwrap(), 3);
        assert_eq!(store::requeue(&pool, &d.code, from, to, 100).await.unwrap(), 0, "each event once");
        assert_eq!(queued(&pool, &d.code).await.len(), 3);
        // A range with no event queues nothing; a cap below the match count queues nothing.
        let old = from - chrono::Duration::days(1);
        assert_eq!(store::requeue(&pool, &d.code, old, from, 100).await.unwrap(), 0);
        replay_with(&state, &d.code, |_, _| true).await;
        assert!(matches!(store::requeue(&pool, &d.code, from, to, 2).await, Err(store::RequeueError::TooMany(2))));
        assert!(queued(&pool, &d.code).await.is_empty());
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_live_fill_reaches_a_logged_on_downstream_without_a_poll() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        serve(&state, &pool, &[&d]).await;
        let port = start_acceptor(&state);
        let mut down = Downstream::connect(port, &d.sender_comp_id, "pw");
        assert!(down.logged_on(5).await);
        let o = order(&pool, p, "API").await;
        let pos = event_row(&pool, o, 1, "order_filled", fill("live-1", 3.0, 11.0, 3.0, 0.0, 11.0)).await;
        state.event_bus().publish_order(OrderLaneEvent::Appended { order_id: o, global_position: pos, event_type: "order_filled".into() });
        let m = down.next_app(3).await.expect("the fill");
        assert_eq!(tag(&m, "17").as_deref(), Some("live-1"));
        down.stop();
        state.fix_sessions().stop();
        gone(&pool, &d.code).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_lagged_lane_replays_for_live_sessions() {
        let (pool, state) = world().await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p]).await;
        serve(&state, &pool, &[&d]).await;
        let port = start_acceptor(&state);
        let mut down = Downstream::connect(port, &d.sender_comp_id, "pw");
        assert!(down.logged_on(5).await);
        // Committed, but its lane event is lost.
        let o = order(&pool, p, "API").await;
        event_row(&pool, o, 1, "order_routed", serde_json::json!({})).await;
        assert!(down.next_app(1).await.is_none());
        // The loops are parked on the lane; more events than it holds, sent without a pause.
        tokio::time::sleep(Duration::from_millis(300)).await;
        for _ in 0..ORDER_LANE_CAPACITY + 10 {
            state.event_bus().publish_order(OrderLaneEvent::PositionChanged { portfolio_id: p, instrument_id: "1".into() });
        }
        assert!(down.next_app(5).await.is_some(), "the lagged lane did not replay");
        down.stop();
        state.fix_sessions().stop();
        gone(&pool, &d.code).await;
    }
}
