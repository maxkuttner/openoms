//! Cancel of the working children of an algo parent.

use crate::auth::AuthContext;
use crate::app_state::AppState;
use axum::http::StatusCode;
use tracing::warn;
use uuid::Uuid;

/// What a children cancel did.
#[derive(Debug, Default)]
pub(crate) struct Children {
    /// Children that got a cancel (a venue request or a local cancel).
    pub cancelled: Vec<Uuid>,
    /// One line per child that could not be cancelled.
    pub failures: Vec<String>,
}

/// Cancels the open children of an algo parent: at the venue when a child is routed, locally when not.
/// An order without an `algo_order` row has none. A child that is closed already is skipped.
pub(crate) async fn cancel_children(state: &AppState, auth: &AuthContext, parent: Uuid, reason: &str) -> Children {
    let mut done = Children::default();
    let kids: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT order_id FROM order_state WHERE parent_order_id = $1 AND contingency = 'algo' \
         AND EXISTS (SELECT 1 FROM algo_order WHERE order_id = $1) \
         AND status NOT IN ('filled', 'canceled', 'rejected', 'expired') ORDER BY order_id",
    )
    .bind(parent)
    .fetch_all(state.pool())
    .await;
    let kids = match kids {
        Ok(kids) => kids,
        Err(e) => {
            done.failures.push(format!("{parent}: could not list the children: {e}"));
            return done;
        }
    };
    for kid in kids {
        match crate::order_entry::cancel_one(state, auth, kid, Some(reason.to_string())).await {
            Ok(_) => done.cancelled.push(kid),
            // 422: the child is closed already (a fill or a cancel got there first). Nothing to do.
            Err(e) if e.status == StatusCode::UNPROCESSABLE_ENTITY => {}
            Err(e) => {
                warn!(order_id = %parent, child = %kid, error = %e.message, "algo child not cancelled");
                done.failures.push(format!("{kid}: {}", e.message));
            }
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use crate::algos::child::tests::{world, W};
    use crate::algos::child::{place_slice, Sent};
    use crate::order_entry::{cancel_checked, cancel_one};
    use crate::risk_kill::{kill, Actor, KillScope};
    use chrono::{Duration, Utc};
    use std::sync::atomic::Ordering::SeqCst;
    use uuid::Uuid;

    async fn slice(w: &W, seq: i32) -> Uuid {
        match place_slice(&w.state, w.parent, seq, Utc::now(), 1.0, Some(101.0)).await.unwrap() {
            Sent::Sent(id) => id,
            other => panic!("not sent: {other:?}"),
        }
    }

    /// A child that never reached the venue.
    async fn unrouted(w: &W, seq: i32) -> Uuid {
        let id = slice(w, seq).await;
        sqlx::query("UPDATE order_state SET external_order_id = NULL, status = 'submitted' WHERE order_id = $1")
            .bind(id)
            .execute(w.state.pool())
            .await
            .unwrap();
        id
    }

    async fn status(w: &W, id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn algo_state(w: &W) -> String {
        sqlx::query_scalar("SELECT state FROM algo_order WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    /// Venue requests: one per submit, 100 per cancel.
    fn venue(w: &W) -> usize {
        w.venue.0.load(SeqCst)
    }

    fn actor(w: &W, admin: bool) -> Actor {
        Actor { principal_id: w.me.principal_id, is_admin: admin }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_parent_cancels_open_children() {
        let w = world("AX1").await;
        let routed = slice(&w, 1).await;
        let local = unrouted(&w, 2).await;
        cancel_checked(&w.state, &w.me, w.parent, Some("stop".into())).await.unwrap();
        assert_eq!((status(&w, w.parent).await.as_str(), algo_state(&w).await.as_str()), ("canceled", "canceled"));
        assert_eq!(status(&w, local).await, "canceled");
        // The venue confirms a routed child later: one request only.
        assert_eq!((status(&w, routed).await.as_str(), venue(&w)), ("routed", 2 + 100));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_parent_stops_the_schedule() {
        let w = world("AX2").await;
        cancel_checked(&w.state, &w.me, w.parent, None).await.unwrap();
        let sent = crate::algos::run::pass_only(&w.state, Utc::now() + Duration::minutes(5), Some(&[w.parent])).await.unwrap();
        assert_eq!((sent, venue(&w)), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_a_partial_parent_keeps_its_fills() {
        let w = world("AX3").await;
        sqlx::query("UPDATE order_state SET status = 'partially_filled', cum_qty = 3, leaves_qty = 7, avg_px = 100 WHERE order_id = $1")
            .bind(w.parent)
            .execute(w.state.pool())
            .await
            .unwrap();
        cancel_checked(&w.state, &w.me, w.parent, None).await.unwrap();
        let (st, cum): (String, f64) = sqlx::query_as("SELECT status, cum_qty::float8 FROM order_state WHERE order_id = $1")
            .bind(w.parent)
            .fetch_one(w.state.pool())
            .await
            .unwrap();
        assert_eq!((st.as_str(), cum), ("canceled", 3.0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancelling_one_child_does_not_stop_the_algo() {
        let w = world("AX4").await;
        let child = unrouted(&w, 1).await;
        cancel_one(&w.state, &w.me, child, None).await.unwrap();
        assert_eq!((algo_state(&w).await.as_str(), status(&w, w.parent).await.as_str()), ("running", "armed"));
        let before = venue(&w);
        let now = Utc::now() + Duration::minutes(10);
        w.state.marks().set_at(w.inst, 99.0, 101.0, now);
        let sent = crate::algos::run::pass_only(&w.state, now, Some(&[w.parent])).await.unwrap();
        assert!(sent > 0 && venue(&w) > before, "the next slice covers the gap");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_cancels_parent_and_children() {
        let w = world("AX5").await;
        let a = slice(&w, 1).await;
        let local = unrouted(&w, 2).await;
        let report = kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert_eq!((status(&w, w.parent).await.as_str(), algo_state(&w).await.as_str()), ("canceled", "canceled"));
        assert_eq!(status(&w, local).await, "canceled");
        // One cancel per routed child.
        assert_eq!(venue(&w), 2 + 100, "{:?}", report.cancel_failures);
        assert_eq!(status(&w, a).await, "routed");
        // A second kill asks again: the venue has not confirmed.
        let again = kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert!(again.cancel_failures.is_empty());
        assert_eq!((venue(&w), status(&w, w.parent).await.as_str()), (2 + 200, "canceled"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_racing_a_slice_never_sends_after_the_kill() {
        let w = world("AX6").await;
        kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        let got = place_slice(&w.state, w.parent, 1, Utc::now(), 1.0, Some(101.0)).await.unwrap();
        // The kill halts the portfolio too: either way nothing is sent.
        assert!(!matches!(got, Sent::Sent(_)) && venue(&w) == 0, "{got:?}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_all_cancels_an_algo_once() {
        let w = world("AX7").await;
        slice(&w, 1).await;
        kill(&w.state, &actor(&w, true), KillScope::All, false).await.unwrap();
        assert_eq!(status(&w, w.parent).await, "canceled");
        assert_eq!(venue(&w), 1 + 100);
    }

    /// Parent closed, child still routed (the venue has not confirmed).
    async fn orphan(name: &str, parent_status: &str) -> (W, Uuid) {
        let w = world(name).await;
        let child = slice(&w, 1).await;
        sqlx::query("UPDATE order_state SET status = $2 WHERE order_id = $1").bind(w.parent).bind(parent_status).execute(w.state.pool()).await.unwrap();
        (w, child)
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_cancels_the_child_of_a_canceled_parent_once() {
        let (w, child) = orphan("AX8", "canceled").await;
        let report = kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        // The Own kill lists twice; the second pass sends nothing.
        assert_eq!((venue(&w), report.cancel_failures.len()), (1 + 100, 0), "{:?}", report.cancel_failures);
        // A second kill asks again. The venue confirms, and a third kill finds nothing.
        kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert_eq!(venue(&w), 1 + 200);
        sqlx::query("UPDATE order_state SET status = 'canceled' WHERE order_id = $1").bind(child).execute(w.state.pool()).await.unwrap();
        kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert_eq!(venue(&w), 1 + 200);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_cancels_the_child_of_a_filled_parent() {
        let (w, child) = orphan("AX9", "filled").await;
        let report = kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert_eq!((venue(&w), report.cancelled), (1 + 100, 1), "{:?}", report.cancel_failures);
        assert_eq!(status(&w, child).await, "routed");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancelling_a_closed_parent_still_cancels_its_children() {
        let (w, _) = orphan("AX10", "canceled").await;
        let done = crate::order_entry::cancel_full(&w.state, &w.me, w.parent, None).await.unwrap();
        assert_eq!((done.children.len(), venue(&w)), (1, 1 + 100));
        // No working child: the plain 422 stays.
        sqlx::query("UPDATE order_state SET status = 'canceled' WHERE parent_order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert!(crate::order_entry::cancel_full(&w.state, &w.me, w.parent, None).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_child_cancel_failure_is_reported() {
        let w = world("AX11").await;
        slice(&w, 1).await;
        w.state.swap_registry(gateway::adapter::BrokerRegistry::new());
        let done = crate::order_entry::cancel_full(&w.state, &w.me, w.parent, None).await.unwrap();
        assert_eq!((status(&w, w.parent).await.as_str(), done.warnings.len()), ("canceled", 1));
        // The kill report carries it too.
        let w2 = world("AX12").await;
        slice(&w2, 1).await;
        w2.state.swap_registry(gateway::adapter::BrokerRegistry::new());
        let report = kill(&w2.state, &actor(&w2, false), KillScope::Own, false).await.unwrap();
        assert!(!report.cancel_failures.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_rejected_cancel_is_sent_again_by_the_next_kill() {
        let (w, _) = orphan("AX13", "canceled").await;
        w.state.swap_registry(gateway::adapter::BrokerRegistry::new());
        let report = kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert!(!report.cancel_failures.is_empty());
        let mut good = gateway::adapter::BrokerRegistry::new();
        good.register("BYBIT", "PAPER", w.venue.clone());
        w.state.swap_registry(good);
        kill(&w.state, &actor(&w, false), KillScope::Own, false).await.unwrap();
        assert_eq!(venue(&w), 1 + 100);
    }
}
