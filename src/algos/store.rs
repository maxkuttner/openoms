//! The stored state of an execution algo and its slices.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use super::schedule::Kind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    PendingApproval,
    Running,
    Done,
    Ended,
    Canceled,
}

impl State {
    pub fn as_str(&self) -> &'static str {
        match self {
            State::PendingApproval => "pending_approval",
            State::Running => "running",
            State::Done => "done",
            State::Ended => "ended",
            State::Canceled => "canceled",
        }
    }

    pub fn parse(s: &str) -> Option<State> {
        match s {
            "pending_approval" => Some(State::PendingApproval),
            "running" => Some(State::Running),
            "done" => Some(State::Done),
            "ended" => Some(State::Ended),
            "canceled" => Some(State::Canceled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Algo {
    pub order_id: Uuid,
    pub kind: Kind,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub slice_secs: i64,
    pub participation: Option<f64>,
    pub complete_at_end: bool,
    pub price_cap: Option<f64>,
    pub arrival_px: f64,
    pub arrival_at: DateTime<Utc>,
    pub curve_source: Option<String>,
    pub state: State,
    pub reason: Option<String>,
}

fn finite(name: &str, v: f64) -> Result<(), sqlx::Error> {
    if v.is_finite() {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(format!("{name} is not finite")))
    }
}

/// A running twap row for tests of other modules.
#[cfg(test)]
pub(crate) fn sample(order_id: Uuid) -> Algo {
    let now = Utc::now();
    Algo {
        order_id,
        kind: Kind::Twap,
        start_at: now,
        end_at: now + chrono::Duration::hours(1),
        slice_secs: 60,
        participation: None,
        complete_at_end: false,
        price_cap: None,
        arrival_px: 100.0,
        arrival_at: now,
        curve_source: None,
        state: State::Running,
        reason: None,
    }
}

/// Store an algo. Call it in the order's transaction.
pub async fn insert(conn: &mut PgConnection, a: &Algo) -> Result<(), sqlx::Error> {
    finite("arrival_px", a.arrival_px)?;
    for (name, v) in [("participation", a.participation), ("price_cap", a.price_cap)] {
        if let Some(v) = v {
            finite(name, v)?;
        }
    }
    let slice_secs = i32::try_from(a.slice_secs).map_err(|_| sqlx::Error::Protocol("slice_secs is out of range".into()))?;
    sqlx::query(
        "INSERT INTO algo_order (order_id, kind, start_at, end_at, slice_secs, participation, complete_at_end, price_cap, \
            arrival_px, arrival_at, curve_source, state, reason) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::float8::numeric, $9, $10, $11, $12, $13)",
    )
    .bind(a.order_id)
    .bind(a.kind.as_str())
    .bind(a.start_at)
    .bind(a.end_at)
    .bind(slice_secs)
    .bind(a.participation)
    .bind(a.complete_at_end)
    .bind(a.price_cap)
    .bind(a.arrival_px)
    .bind(a.arrival_at)
    .bind(&a.curve_source)
    .bind(a.state.as_str())
    .bind(&a.reason)
    .execute(conn)
    .await?;
    Ok(())
}

const COLUMNS: &str = "order_id, kind, start_at, end_at, slice_secs, participation, complete_at_end, price_cap::float8 AS price_cap, \
    arrival_px, arrival_at, curve_source, state, reason";

fn algo_from(row: &sqlx::postgres::PgRow) -> Result<Algo, sqlx::Error> {
    let kind: String = row.get("kind");
    let state: String = row.get("state");
    let bad = |what: &str, v: &str| sqlx::Error::Protocol(format!("unknown algo {what} {v}"));
    Ok(Algo {
        order_id: row.get("order_id"),
        kind: Kind::parse(&kind).ok_or_else(|| bad("kind", &kind))?,
        start_at: row.get("start_at"),
        end_at: row.get("end_at"),
        slice_secs: i64::from(row.get::<i32, _>("slice_secs")),
        participation: row.get("participation"),
        complete_at_end: row.get("complete_at_end"),
        price_cap: row.get("price_cap"),
        arrival_px: row.get("arrival_px"),
        arrival_at: row.get("arrival_at"),
        curve_source: row.get("curve_source"),
        state: State::parse(&state).ok_or_else(|| bad("state", &state))?,
        reason: row.get("reason"),
    })
}

pub async fn load(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Algo>, sqlx::Error> {
    let row = sqlx::query(&format!("SELECT {COLUMNS} FROM algo_order WHERE order_id = $1"))
        .bind(order_id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(algo_from).transpose()
}

/// All running algos. `start_at` is not checked here: the pass decides.
pub async fn running(pool: &PgPool) -> Result<Vec<Algo>, sqlx::Error> {
    let rows = sqlx::query(&format!("SELECT {COLUMNS} FROM algo_order WHERE state = 'running' ORDER BY created_at"))
        .fetch_all(pool)
        .await?;
    rows.iter().map(algo_from).collect()
}

/// An approved parent starts. The window starts no earlier than `now` and keeps its length.
/// The arrival price is reset to the live one (`arrival_px` at `arrival_at`).
/// Returns whether a row changed.
pub async fn start_approved(
    conn: &mut PgConnection,
    order_id: Uuid,
    now: DateTime<Utc>,
    arrival_px: f64,
    arrival_at: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    finite("arrival_px", arrival_px)?;
    let moved = sqlx::query(
        "UPDATE algo_order SET state = 'running', reason = NULL, \
            end_at = CASE WHEN start_at < $2 THEN end_at + ($2 - start_at) ELSE end_at END, \
            start_at = GREATEST(start_at, $2), arrival_px = $3, arrival_at = $4 \
         WHERE order_id = $1 AND state = 'pending_approval'",
    )
    .bind(order_id)
    .bind(now)
    .bind(arrival_px)
    .bind(arrival_at)
    .execute(conn)
    .await?;
    Ok(moved.rows_affected() == 1)
}

/// Move an algo out of `pending_approval` or `running`. Returns whether a row changed.
/// `pending_approval` is only set at insert, so it is refused as a target.
/// `reason` is overwritten: `None` clears it.
pub async fn set_state(conn: &mut PgConnection, order_id: Uuid, state: State, reason: Option<&str>) -> Result<bool, sqlx::Error> {
    if state == State::PendingApproval {
        return Ok(false);
    }
    let done = sqlx::query(
        "UPDATE algo_order SET state = $2, reason = $3 WHERE order_id = $1 AND state IN ('pending_approval', 'running')",
    )
    .bind(order_id)
    .bind(state.as_str())
    .bind(reason)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Ends an algo whose parent the scheduler cancelled: `state` and `reason` replace what the cancel wrote.
/// Works from `running` and from `canceled` (the parent cancel moves it there first).
pub async fn finish(conn: &mut PgConnection, order_id: Uuid, state: State, reason: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("UPDATE algo_order SET state = $2, reason = $3 WHERE order_id = $1 AND state IN ('running', 'canceled')")
        .bind(order_id)
        .bind(state.as_str())
        .bind(reason)
        .execute(conn)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Claim a slice. Returns the child order id for a new claim, `None` if the slice was claimed before.
pub async fn claim_slice(
    conn: &mut PgConnection,
    order_id: Uuid,
    seq: i32,
    due_at: DateTime<Utc>,
    qty: f64,
    price: Option<f64>,
) -> Result<Option<Uuid>, sqlx::Error> {
    finite("qty", qty)?;
    if let Some(p) = price {
        finite("price", p)?;
    }
    let child_id = Uuid::new_v5(&order_id, &seq.to_be_bytes());
    let done = sqlx::query(
        "INSERT INTO algo_slice (order_id, seq, due_at, qty, price, child_order_id) VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT DO NOTHING",
    )
    .bind(order_id)
    .bind(seq)
    .bind(due_at)
    .bind(qty)
    .bind(price)
    .bind(child_id)
    .execute(conn)
    .await?;
    Ok((done.rows_affected() > 0).then_some(child_id))
}

pub async fn refuse_slice(conn: &mut PgConnection, order_id: Uuid, seq: i32, reason: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE algo_slice SET refused = $3 WHERE order_id = $1 AND seq = $2")
        .bind(order_id)
        .bind(seq)
        .bind(reason)
        .execute(conn)
        .await?;
    Ok(())
}

/// The next free slice number, from 1.
#[cfg(test)]
pub async fn next_seq(conn: &mut PgConnection, order_id: Uuid) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT COALESCE(max(seq), 0) + 1 FROM algo_slice WHERE order_id = $1")
        .bind(order_id)
        .fetch_one(conn)
        .await
}

/// How many of the last `n` slices were refused: marked on the slice, or their child ended `rejected`.
/// The second part comes from the order, so it does not depend on a write after the commit.
pub async fn recent_refusals(conn: &mut PgConnection, order_id: Uuid, n: i64) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT s.refused, o.status FROM algo_slice s \
           LEFT JOIN order_state o ON o.order_id = s.child_order_id \
           WHERE s.order_id = $1 ORDER BY s.seq DESC LIMIT $2) last \
         WHERE refused IS NOT NULL OR status = 'rejected'",
    )
    .bind(order_id)
    .bind(n)
    .fetch_one(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algos::schedule::Kind;
    use crate::strategies::test_support as t;
    use chrono::{Duration, Utc};
    use sqlx::PgPool;

    struct Seed {
        order: Uuid,
        portfolio: Uuid,
        principal: Uuid,
        account: Uuid,
        connection: String,
    }

    async fn order_row(pool: &PgPool, s: &Seed, order: Uuid, contingency: Option<&str>) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, contingency) \
             VALUES ($1, 'test', $2, $3, $4, $5, '1', 'buy', 'limit', 'gtc', 1, 10, 10, 0, 'submitted', 0, $6)",
        )
        .bind(order)
        .bind(s.principal)
        .bind(s.portfolio)
        .bind(s.account)
        .bind(&s.connection)
        .bind(contingency)
        .execute(pool)
        .await
        .map(|_| ())
    }

    async fn seed(pool: &PgPool) -> Seed {
        let portfolio = t::portfolio(pool).await;
        let principal = t::user(pool, "viewer", "ACTIVE").await;
        let account = t::seed_account(pool, portfolio).await;
        let connection: String =
            sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(pool).await.unwrap();
        let s = Seed { order: Uuid::new_v4(), portfolio, principal, account, connection };
        order_row(pool, &s, s.order, None).await.unwrap();
        s
    }

    /// Remove only what `seed` made.
    async fn drop_seed(pool: &PgPool, s: &Seed) {
        sqlx::query("DELETE FROM algo_order WHERE order_id IN (SELECT order_id FROM order_state WHERE portfolio_id = $1)")
            .bind(s.portfolio)
            .execute(pool)
            .await
            .unwrap();
        for (sql, id) in [
            ("DELETE FROM order_state WHERE portfolio_id = $1", s.portfolio),
            ("DELETE FROM account WHERE id = $1", s.account),
            ("DELETE FROM portfolio WHERE id = $1", s.portfolio),
            ("DELETE FROM principal WHERE id = $1", s.principal),
        ] {
            sqlx::query(sql).bind(id).execute(pool).await.unwrap();
        }
        sqlx::query("DELETE FROM broker_connection WHERE code = $1").bind(&s.connection).execute(pool).await.unwrap();
    }

    fn algo(order: Uuid, kind: Kind) -> Algo {
        let start = Utc::now();
        Algo {
            order_id: order,
            kind,
            start_at: start,
            end_at: start + Duration::hours(1),
            slice_secs: 60,
            participation: if kind == Kind::Pov { Some(0.1) } else { None },
            complete_at_end: true,
            price_cap: Some(101.5),
            arrival_px: 100.25,
            arrival_at: start,
            curve_source: Some("history".into()),
            state: State::Running,
            reason: None,
        }
    }

    #[tokio::test]
    #[ignore]
    async fn algo_round_trips() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        let mut a = algo(s.order, Kind::Pov);
        a.reason = Some("why".into());
        insert(&mut conn, &a).await.unwrap();
        let got = load(&mut conn, s.order).await.unwrap().unwrap();
        // Postgres keeps microseconds.
        assert_eq!(got.start_at.timestamp_micros(), a.start_at.timestamp_micros());
        assert_eq!(got.end_at.timestamp_micros(), a.end_at.timestamp_micros());
        assert_eq!(got.arrival_at.timestamp_micros(), a.arrival_at.timestamp_micros());
        assert_eq!((got.kind, got.slice_secs, got.participation), (Kind::Pov, 60, Some(0.1)));
        assert_eq!((got.complete_at_end, got.price_cap, got.arrival_px), (true, Some(101.5), 100.25));
        assert_eq!((got.curve_source, got.state, got.reason), (Some("history".into()), State::Running, Some("why".into())));
        assert!(load(&mut conn, Uuid::new_v4()).await.unwrap().is_none());
        assert!(running(&pool).await.unwrap().iter().any(|r| r.order_id == s.order));
        drop(conn);
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn pov_needs_participation_and_others_must_not_have_it() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        let mut pov = algo(s.order, Kind::Pov);
        pov.participation = None;
        assert!(insert(&mut conn, &pov).await.is_err());
        let mut twap = algo(s.order, Kind::Twap);
        twap.participation = Some(0.1);
        assert!(insert(&mut conn, &twap).await.is_err());
        let mut high = algo(s.order, Kind::Pov);
        high.participation = Some(0.6);
        assert!(insert(&mut conn, &high).await.is_err());
        for bad in [f64::NAN, f64::INFINITY] {
            let mut a = algo(s.order, Kind::Pov);
            a.participation = Some(bad);
            assert!(insert(&mut conn, &a).await.is_err());
            let mut a = algo(s.order, Kind::Twap);
            a.arrival_px = bad;
            assert!(insert(&mut conn, &a).await.is_err());
            let mut a = algo(s.order, Kind::Twap);
            a.price_cap = Some(bad);
            assert!(insert(&mut conn, &a).await.is_err());
        }
        assert!(load(&mut conn, s.order).await.unwrap().is_none());
        drop(conn);
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn claim_slice_is_once() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        insert(&mut conn, &algo(s.order, Kind::Twap)).await.unwrap();
        assert_eq!(next_seq(&mut conn, s.order).await.unwrap(), 1);
        let due = Utc::now();
        let first = claim_slice(&mut conn, s.order, 1, due, 2.0, Some(100.0)).await.unwrap();
        let second = claim_slice(&mut conn, s.order, 1, due, 2.0, Some(100.0)).await.unwrap();
        assert!(first.is_some());
        assert!(second.is_none());
        assert!(claim_slice(&mut conn, s.order, 2, due, f64::NAN, None).await.is_err());
        assert_eq!(next_seq(&mut conn, s.order).await.unwrap(), 2);
        refuse_slice(&mut conn, s.order, 1, "risk").await.unwrap();
        claim_slice(&mut conn, s.order, 2, due, 1.0, None).await.unwrap().unwrap();
        assert_eq!(recent_refusals(&mut conn, s.order, 1).await.unwrap(), 0);
        assert_eq!(recent_refusals(&mut conn, s.order, 2).await.unwrap(), 1);
        drop(conn);
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn claim_slice_child_id_is_stable() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        insert(&mut conn, &algo(s.order, Kind::Twap)).await.unwrap();
        let due = Utc::now();
        let id = claim_slice(&mut conn, s.order, 7, due, 1.0, None).await.unwrap().unwrap();
        assert_eq!(id, Uuid::new_v5(&s.order, &7i32.to_be_bytes()));
        let stored: Uuid =
            sqlx::query_scalar("SELECT child_order_id FROM algo_slice WHERE order_id = $1 AND seq = 7").bind(s.order).fetch_one(&mut *conn).await.unwrap();
        assert_eq!(stored, id);
        assert_ne!(id, Uuid::new_v5(&s.order, &8i32.to_be_bytes()));
        drop(conn);
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn set_state_only_moves_forward() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        insert(&mut conn, &algo(s.order, Kind::Twap)).await.unwrap();
        assert!(set_state(&mut conn, s.order, State::Done, None).await.unwrap());
        assert!(!set_state(&mut conn, s.order, State::Canceled, Some("late")).await.unwrap());
        let got = load(&mut conn, s.order).await.unwrap().unwrap();
        assert_eq!((got.state, got.reason), (State::Done, None));
        assert!(!set_state(&mut conn, Uuid::new_v4(), State::Done, None).await.unwrap());
        assert!(!running(&pool).await.unwrap().iter().any(|r| r.order_id == s.order));
        drop(conn);
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn store_guards() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        let mut capped = algo(s.order, Kind::Twap);
        capped.price_cap = Some(0.0);
        assert!(insert(&mut conn, &capped).await.is_err());
        insert(&mut conn, &algo(s.order, Kind::Twap)).await.unwrap();
        let due = Utc::now();
        assert!(claim_slice(&mut conn, s.order, 0, due, 1.0, None).await.is_err());
        assert!(claim_slice(&mut conn, s.order, 1, due, 0.0, None).await.is_err());
        assert!(claim_slice(&mut conn, s.order, 1, due, 1.0, Some(0.0)).await.is_err());
        // Two slices cannot share a child id.
        let id = claim_slice(&mut conn, s.order, 1, due, 1.0, None).await.unwrap().unwrap();
        let dup = sqlx::query("INSERT INTO algo_slice (order_id, seq, due_at, qty, child_order_id) VALUES ($1, 2, now(), 1, $2)")
            .bind(s.order)
            .bind(id)
            .execute(&mut *conn)
            .await;
        assert!(dup.is_err());
        let null = sqlx::query("INSERT INTO algo_slice (order_id, seq, due_at, qty) VALUES ($1, 3, now(), 1)").bind(s.order).execute(&mut *conn).await;
        assert!(null.is_err());
        // pending_approval is never a target.
        assert!(!set_state(&mut conn, s.order, State::PendingApproval, None).await.unwrap());
        assert_eq!(load(&mut conn, s.order).await.unwrap().unwrap().state, State::Running);
        drop(conn);
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn a_child_may_carry_contingency_algo() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        order_row(&pool, &s, Uuid::new_v4(), Some("algo")).await.unwrap();
        assert!(order_row(&pool, &s, Uuid::new_v4(), Some("x")).await.is_err());
        drop_seed(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn deleting_nothing_orphans_slices() {
        let pool = t::dev_pool().await;
        let s = seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        let due = Utc::now();
        // A slice needs its algo row.
        assert!(claim_slice(&mut conn, s.order, 1, due, 1.0, None).await.is_err());
        insert(&mut conn, &algo(s.order, Kind::Twap)).await.unwrap();
        claim_slice(&mut conn, s.order, 1, due, 1.0, None).await.unwrap().unwrap();
        // The order row stays while the algo row points at it.
        assert!(sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(s.order).execute(&mut *conn).await.is_err());
        sqlx::query("DELETE FROM algo_order WHERE order_id = $1").bind(s.order).execute(&mut *conn).await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM algo_slice WHERE order_id = $1").bind(s.order).fetch_one(&mut *conn).await.unwrap();
        assert_eq!(left, 0);
        drop(conn);
        drop_seed(&pool, &s).await;
    }
}
