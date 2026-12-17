//! The arrival price of an order: the market when the order starts to work.
//! A stale or missing price is stored as NULL. It never refuses an order.

use crate::marks::Mark;
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

/// The arrival price of a mark, with the ERO-31 freshness rule. One place for the rule.
pub fn price_for(mark: Option<Mark>, now: DateTime<Utc>) -> Option<(f64, DateTime<Utc>)> {
    crate::algos::place::fresh_price(mark, now)
}

/// Sets the arrival price of an order that has none. With `None` it does nothing.
pub async fn stamp(conn: &mut PgConnection, order_id: Uuid, at: Option<(f64, DateTime<Utc>)>) -> Result<(), sqlx::Error> {
    let Some((px, ts)) = at else { return Ok(()) };
    sqlx::query("UPDATE order_state SET arrival_px = $2::float8, arrival_at = $3 WHERE order_id = $1 AND arrival_px IS NULL AND arrival_at IS NULL")
        .bind(order_id)
        .bind(px)
        .bind(ts)
        .execute(conn)
        .await?;
    Ok(())
}

/// Replaces the arrival price (approval, stop trigger). With `None` the old price is cleared:
/// it is from before the order started to work.
pub async fn restamp(conn: &mut PgConnection, order_id: Uuid, at: Option<(f64, DateTime<Utc>)>) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE order_state SET arrival_px = $2::float8, arrival_at = $3 WHERE order_id = $1")
        .bind(order_id)
        .bind(at.map(|a| a.0))
        .bind(at.map(|a| a.1))
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::app_state::AppState;
    use crate::order_entry::tests::{stop_request, synthetic_world};
    use crate::order_entry::{submit, Origin};
    use chrono::Duration;

    struct W {
        state: AppState,
        me: AuthContext,
        pf: Uuid,
        inst: i64,
    }

    async fn world(suffix: &str) -> W {
        let (state, me, pf, inst, _) = synthetic_world(suffix).await;
        W { state, me, pf, inst }
    }

    /// A limit buy of 1 at 100.
    fn plain(w: &W) -> crate::handlers::SubmitOrderRequest {
        stop_request(w.pf, w.inst, serde_json::json!({ "side": "buy", "order_type": "limit", "limit_price": 100.0, "stop_price": null }))
    }

    /// A time with whole microseconds, as the database keeps it.
    fn ago(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_micros((Utc::now() - Duration::seconds(secs)).timestamp_micros()).unwrap()
    }

    async fn arrival(w: &W, id: &str) -> (Option<f64>, Option<DateTime<Utc>>) {
        sqlx::query_as("SELECT arrival_px::float8, arrival_at FROM order_state WHERE order_id = $1::uuid")
            .bind(id)
            .fetch_one(w.state.pool())
            .await
            .unwrap()
    }

    #[test]
    fn price_for_uses_the_fresh_price_rule() {
        let now = Utc::now();
        let mark = |bid, ask, last, age| Mark { bid, ask, last, ts: now - Duration::seconds(age), source: "TEST", delayed: false };
        assert_eq!(price_for(None, now), None);
        assert_eq!(price_for(Some(mark(99.0, 101.0, None, 2)), now).map(|p| p.0), Some(100.0));
        assert_eq!(price_for(Some(mark(0.0, 0.0, Some(7.0), 2)), now).map(|p| p.0), Some(7.0));
        assert_eq!(price_for(Some(mark(99.0, 101.0, None, 300)), now), None);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_plain_order_gets_the_fresh_mid_as_arrival() {
        let w = world("TA1").await;
        let ts = ago(2);
        w.state.marks().set_at(w.inst, 99.0, 101.0, ts);
        let req = plain(&w);
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        assert_eq!(arrival(&w, &id).await, (Some(100.0), Some(ts)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_last_only_mark_is_the_arrival_price() {
        let w = world("TA2").await;
        w.state.marks().set(w.inst, 0.0, 0.0, Some(42.5), "TEST", false);
        // `set` stamps the time itself: read it back
        let mark = w.state.marks().get_any(w.inst).unwrap();
        assert!(!mark.is_two_sided());
        let req = plain(&w);
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        // Postgres keeps microseconds; Linux clocks give nanoseconds
        let stored = DateTime::from_timestamp_micros(mark.ts.timestamp_micros()).unwrap();
        assert_eq!(arrival(&w, &id).await, (Some(42.5), Some(stored)));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stale_mark_leaves_arrival_null_and_the_order_is_accepted() {
        let w = world("TA3").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, ago(300));
        let req = plain(&w);
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        assert_eq!(arrival(&w, &id).await, (None, None));
        // no mark at all
        let w = world("TA3B").await;
        let req = plain(&w);
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        assert_eq!(arrival(&w, &id).await, (None, None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn every_origin_that_submits_gets_an_arrival_price() {
        // The test venue repeats its venue order id, so each origin has its own world.
        for (n, origin) in [Origin::Api, Origin::Fix { cl_ord_id: "ta4".into() }, Origin::Flatten].into_iter().enumerate() {
            let w = world(&format!("TA4{n}")).await;
            let ts = ago(1);
            w.state.marks().set_at(w.inst, 199.0, 201.0, ts);
            let req = plain(&w);
            let id = req.order_id.clone();
            submit(&w.state, &w.me, req, origin).await.unwrap();
            assert_eq!(arrival(&w, &id).await, (Some(200.0), Some(ts)));
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_algo_child_is_not_stamped() {
        let w = crate::algos::child::tests::world("TA5").await;
        let crate::algos::child::Sent::Sent(child) =
            crate::algos::child::place_slice(&w.state, w.parent, 1, Utc::now(), 2.0, Some(101.0)).await.unwrap()
        else {
            panic!("not sent")
        };
        let row: (Option<f64>, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT arrival_px::float8, arrival_at FROM order_state WHERE order_id = $1").bind(child).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(row, (None, None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_algo_parent_keeps_its_algo_row_price() {
        let w = crate::algos::child::tests::world("TA6").await;
        let id = w.parent.to_string();
        let order: (Option<f64>, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT arrival_px::float8, arrival_at FROM order_state WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(order, (None, None));
        let algo: f64 = sqlx::query_scalar("SELECT arrival_px FROM algo_order WHERE order_id = $1::uuid").bind(&id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(algo, 100.0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn stamp_keeps_a_price_and_restamp_replaces_it() {
        let w = world("TA7").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, ago(1));
        let req = plain(&w);
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        let mut conn = w.state.pool().acquire().await.unwrap();
        let t = ago(0);
        stamp(&mut conn, id, Some((5.0, t))).await.unwrap();
        assert_eq!(arrival(&w, &id.to_string()).await.0, Some(100.0));
        restamp(&mut conn, id, Some((5.0, t))).await.unwrap();
        assert_eq!(arrival(&w, &id.to_string()).await, (Some(5.0), Some(t)));
        restamp(&mut conn, id, None).await.unwrap();
        assert_eq!(arrival(&w, &id.to_string()).await, (None, None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn order_tca_columns_exist() {
        let w = world("TA8").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, ago(1));
        let req = plain(&w);
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO order_tca (order_id, portfolio_id, instrument_id, side, filled_qty, avg_px, notional, currency, vwap_from, vwap_to, arrival_reason) \
             VALUES ($1, $2, $3, 'buy', 1, 100, 100, 'USD', $4, $4, 'no price')",
        )
        .bind(id)
        .bind(w.pf)
        .bind(w.inst.to_string())
        .bind(now)
        .execute(w.state.pool())
        .await
        .unwrap();
        let (bars, reason): (i32, Option<String>) = sqlx::query_as("SELECT vwap_bars, arrival_reason FROM order_tca WHERE order_id = $1").bind(id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((bars, reason.as_deref()), (0, Some("no price")));
    }
}
