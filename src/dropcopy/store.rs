//! Drop copy sessions and their queue. The queue is filled by a trigger on
//! `order_event` (migration 0097); nothing here sends a message.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use gateway::fix_acceptor::SessionKey;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

const SELECT: &str = "SELECT code, sender_comp_id, target_comp_id, allowed_addresses, portfolio_ids, enabled FROM drop_copy";

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct DropCopy {
    pub code: String,
    pub sender_comp_id: String,
    pub target_comp_id: String,
    pub allowed_addresses: Vec<String>,
    /// `None`: every portfolio.
    pub portfolio_ids: Option<Vec<Uuid>>,
    pub enabled: bool,
}

pub fn session_key(d: &DropCopy) -> SessionKey {
    SessionKey { sender_comp_id: d.sender_comp_id.clone(), target_comp_id: d.target_comp_id.clone() }
}

/// A session as the logon check needs it. The hash is read nowhere else.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct DropCopyLogon {
    pub code: String,
    pub sender_comp_id: String,
    pub target_comp_id: String,
    pub password_hash: String,
    pub allowed_addresses: Vec<String>,
    pub enabled: bool,
}

impl DropCopyLogon {
    pub fn key(&self) -> SessionKey {
        SessionKey { sender_comp_id: self.sender_comp_id.clone(), target_comp_id: self.target_comp_id.clone() }
    }
}

#[derive(Debug)]
pub enum CreateError {
    /// The code or the CompID pair is already used.
    Taken(&'static str),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CreateError {
    fn from(e: sqlx::Error) -> Self {
        match &e {
            sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => CreateError::Taken("code or CompIDs already used"),
            _ => CreateError::Db(e),
        }
    }
}

pub async fn list(pool: &PgPool) -> Result<Vec<DropCopy>, sqlx::Error> {
    sqlx::query_as(&format!("{SELECT} ORDER BY code")).fetch_all(pool).await
}

pub async fn get(pool: &PgPool, code: &str) -> Result<Option<DropCopy>, sqlx::Error> {
    sqlx::query_as(&format!("{SELECT} WHERE code = $1")).bind(code).fetch_optional(pool).await
}

/// Every session with its hash, for the logon snapshot.
pub async fn logons(pool: &PgPool) -> Result<Vec<DropCopyLogon>, sqlx::Error> {
    sqlx::query_as("SELECT code, sender_comp_id, target_comp_id, password_hash, allowed_addresses, enabled FROM drop_copy ORDER BY code")
        .fetch_all(pool)
        .await
}

pub async fn get_by_comp_ids(pool: &PgPool, sender: &str, target: &str) -> Result<Option<DropCopy>, sqlx::Error> {
    sqlx::query_as(&format!("{SELECT} WHERE sender_comp_id = $1 AND target_comp_id = $2"))
        .bind(sender)
        .bind(target)
        .fetch_optional(pool)
        .await
}

/// Add a session; the password is stored as a bcrypt hash.
pub async fn create(
    pool: &PgPool,
    code: &str,
    sender: &str,
    target: &str,
    password: &str,
    addresses: &[String],
    portfolio_ids: Option<&[Uuid]>,
) -> Result<DropCopy, CreateError> {
    let plain = password.to_string();
    let hash = tokio::task::spawn_blocking(move || crate::strategies::hash_fix_password(&plain))
        .await
        .expect("hash task");
    let mut tx = pool.begin().await?;
    let strategy: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM strategy WHERE sender_comp_id = $1 AND target_comp_id = $2)")
        .bind(sender)
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
    if strategy {
        return Err(CreateError::Taken("the CompIDs belong to a strategy"));
    }
    let row = sqlx::query_as(&format!(
        "INSERT INTO drop_copy (code, sender_comp_id, target_comp_id, password_hash, allowed_addresses, portfolio_ids) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING code, sender_comp_id, target_comp_id, allowed_addresses, portfolio_ids, enabled"
    ))
    .bind(code)
    .bind(sender)
    .bind(target)
    .bind(hash)
    .bind(addresses)
    .bind(portfolio_ids)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// A changed session, and whether the acceptor's session set changed with it
/// (enabled or addresses; a portfolio edit changes nothing there).
pub struct Updated {
    pub session: DropCopy,
    pub session_changed: bool,
}

/// Change a session. `portfolio_ids`: `None` keeps it, `Some(None)` means
/// every portfolio. Disabling clears the queue; narrowing the portfolios
/// drops the queued rows of the portfolios left out.
pub async fn update(
    pool: &PgPool,
    code: &str,
    enabled: Option<bool>,
    addresses: Option<&[String]>,
    portfolio_ids: Option<Option<&[Uuid]>>,
) -> Result<Option<Updated>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // One change at a time. The trigger takes row locks, not this table lock,
    // so it does not wait on it and cannot deadlock with it.
    sqlx::query("LOCK TABLE drop_copy IN SHARE ROW EXCLUSIVE MODE").execute(&mut *tx).await?;
    let Some(before) = sqlx::query_as::<_, DropCopy>(&format!("{SELECT} WHERE code = $1")).bind(code).fetch_optional(&mut *tx).await? else {
        return Ok(None);
    };
    let row: Option<DropCopy> = sqlx::query_as(
        "UPDATE drop_copy SET enabled = COALESCE($2, enabled), allowed_addresses = COALESCE($3, allowed_addresses), \
            portfolio_ids = CASE WHEN $4 THEN $5 ELSE portfolio_ids END \
         WHERE code = $1 \
         RETURNING code, sender_comp_id, target_comp_id, allowed_addresses, portfolio_ids, enabled",
    )
    .bind(code)
    .bind(enabled)
    .bind(addresses)
    .bind(portfolio_ids.is_some())
    .bind(portfolio_ids.flatten())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    if !row.enabled {
        clear_queue(&mut tx, code).await?;
    } else if let Some(ids) = &row.portfolio_ids {
        sqlx::query(
            "DELETE FROM drop_copy_queue q USING order_event e, order_state o \
             WHERE q.drop_copy_code = $1 AND e.global_position = q.global_position \
               AND o.order_id = e.order_id AND NOT (o.portfolio_id = ANY($2))",
        )
        .bind(code)
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let session_changed = before.enabled != row.enabled || before.allowed_addresses != row.allowed_addresses;
    Ok(Some(Updated { session: row, session_changed }))
}

/// The queue goes with the row.
pub async fn delete(pool: &PgPool, code: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM drop_copy WHERE code = $1").bind(code).execute(pool).await?;
    Ok(done.rows_affected() > 0)
}

/// Queued rows and the oldest `queued_at`, per session that has any.
pub async fn backlog(pool: &PgPool) -> Result<HashMap<String, (i64, Option<DateTime<Utc>>)>, sqlx::Error> {
    let rows = sqlx::query("SELECT drop_copy_code, count(*) AS queued, min(queued_at) AS oldest FROM drop_copy_queue GROUP BY 1")
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(|r| (r.get("drop_copy_code"), (r.get("queued"), r.get("oldest")))).collect())
}

/// Most rows one replay request may queue.
pub const MAX_REQUEUE: i64 = 100_000;

#[derive(Debug)]
pub enum RequeueError {
    NotFound,
    Disabled,
    /// More than the cap match; nothing was queued.
    TooMany(i64),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for RequeueError {
    fn from(e: sqlx::Error) -> Self {
        RequeueError::Db(e)
    }
}

/// Put every execution event of the session's portfolios with a trade time in
/// `[from, to)` back in the queue. A row already queued stays as it is.
/// Returns how many rows were added.
pub async fn requeue(pool: &PgPool, code: &str, from: DateTime<Utc>, to: DateTime<Utc>, cap: i64) -> Result<i64, RequeueError> {
    let session = get(pool, code).await?.ok_or(RequeueError::NotFound)?;
    if !session.enabled {
        return Err(RequeueError::Disabled);
    }
    const MATCHING: &str = "FROM order_event e JOIN order_state o ON o.order_id = e.order_id \
        WHERE e.event_type IN ('order_routed', 'order_partially_filled', 'order_filled', 'order_canceled', 'order_rejected', 'order_expired') \
          AND ($1::uuid[] IS NULL OR o.portfolio_id = ANY($1)) \
          AND COALESCE(e.occurred_at, e.created_at AT TIME ZONE 'UTC') >= $2 \
          AND COALESCE(e.occurred_at, e.created_at AT TIME ZONE 'UTC') < $3";
    let found: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM (SELECT 1 {MATCHING} LIMIT $4) t"))
        .bind(&session.portfolio_ids)
        .bind(from)
        .bind(to)
        .bind(cap + 1)
        .fetch_one(pool)
        .await?;
    if found > cap {
        return Err(RequeueError::TooMany(cap));
    }
    let done = sqlx::query(&format!(
        "INSERT INTO drop_copy_queue (drop_copy_code, global_position) SELECT $4, e.global_position {MATCHING} ON CONFLICT DO NOTHING"
    ))
    .bind(&session.portfolio_ids)
    .bind(from)
    .bind(to)
    .bind(code)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() as i64)
}

pub async fn clear_queue(conn: &mut PgConnection, code: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM drop_copy_queue WHERE drop_copy_code = $1").bind(code).execute(conn).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::test_support::{dev_pool, portfolio, seed_account, seed_strategy, user};

    fn code() -> String {
        format!("dc-{}", &Uuid::new_v4().simple().to_string()[..16])
    }

    /// A session with fresh CompIDs on the given portfolios.
    async fn session(pool: &PgPool, portfolios: Option<&[Uuid]>) -> DropCopy {
        let c = code();
        create(pool, &c, &c, "OMS", "pw", &[], portfolios).await.unwrap()
    }

    /// An order of `portfolio`; returns its id.
    async fn order(pool: &PgPool, portfolio: Uuid) -> Uuid {
        let owner = user(pool, "trader", "ACTIVE").await;
        let account = seed_account(pool, portfolio).await;
        let connection: String =
            sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(pool).await.unwrap();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, origin) \
             VALUES ($1, 'dc', $2, $3, $4, $5, '1', 'buy', 'limit', 'gtc', 1, 1, 1, 0, 'submitted', 0, 'API')",
        )
        .bind(id)
        .bind(owner)
        .bind(portfolio)
        .bind(account)
        .bind(connection)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    /// Insert an event; returns its position. order_event is append-only.
    async fn event(pool: &PgPool, order: Uuid, version: i64, kind: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO order_event (order_id, version, event_id, event_type) VALUES ($1, $2, $3, $4) RETURNING global_position",
        )
        .bind(order)
        .bind(version)
        .bind(Uuid::new_v4())
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn queued(pool: &PgPool, code: &str) -> Vec<i64> {
        sqlx::query_scalar("SELECT global_position FROM drop_copy_queue WHERE drop_copy_code = $1 ORDER BY global_position")
            .bind(code)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn trigger_queues_only_matching_portfolios() {
        let pool = dev_pool().await;
        let (p1, p2) = (portfolio(&pool).await, portfolio(&pool).await);
        let on_p1 = session(&pool, Some(&[p1])).await;
        let (o1, o2) = (order(&pool, p1).await, order(&pool, p2).await);
        let e1 = event(&pool, o1, 1, "order_filled").await;
        event(&pool, o2, 1, "order_filled").await;
        assert_eq!(queued(&pool, &on_p1.code).await, vec![e1]);
        delete(&pool, &on_p1.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn an_all_portfolios_session_queues_every_order() {
        let pool = dev_pool().await;
        let all = session(&pool, None).await;
        let (a, b) = (order(&pool, portfolio(&pool).await).await, order(&pool, portfolio(&pool).await).await);
        let (ea, eb) = (event(&pool, a, 1, "order_routed").await, event(&pool, b, 1, "order_canceled").await);
        let q = queued(&pool, &all.code).await;
        assert!(q.contains(&ea) && q.contains(&eb));
        // The key rises with the events.
        assert!(ea < eb);
        delete(&pool, &all.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_disabled_session_queues_nothing() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, Some(&[p])).await;
        update(&pool, &s.code, Some(false), None, None).await.unwrap();
        let o = order(&pool, p).await;
        event(&pool, o, 1, "order_filled").await;
        assert!(queued(&pool, &s.code).await.is_empty());
        update(&pool, &s.code, Some(true), None, None).await.unwrap();
        let later = event(&pool, o, 2, "order_partially_filled").await;
        assert_eq!(queued(&pool, &s.code).await, vec![later]);
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn disabling_clears_the_queue() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, Some(&[p])).await;
        let o = order(&pool, p).await;
        event(&pool, o, 1, "order_routed").await;
        assert_eq!(queued(&pool, &s.code).await.len(), 1);
        assert_eq!(backlog(&pool).await.unwrap()[&s.code].0, 1);
        update(&pool, &s.code, Some(false), None, None).await.unwrap();
        assert!(queued(&pool, &s.code).await.is_empty());
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn narrowing_the_portfolios_drops_queued_rows_left_out() {
        let pool = dev_pool().await;
        let (p1, p2) = (portfolio(&pool).await, portfolio(&pool).await);
        let s = session(&pool, None).await;
        let (o1, o2) = (order(&pool, p1).await, order(&pool, p2).await);
        let e1 = event(&pool, o1, 1, "order_routed").await;
        event(&pool, o2, 1, "order_routed").await;
        update(&pool, &s.code, None, None, Some(Some(&[p1]))).await.unwrap();
        assert_eq!(queued(&pool, &s.code).await, vec![e1]);
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn only_execution_events_are_queued() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, Some(&[p])).await;
        let o = order(&pool, p).await;
        for (v, kind) in [(1, "order_submitted"), (2, "order_fee_charged")] {
            event(&pool, o, v, kind).await;
        }
        assert!(queued(&pool, &s.code).await.is_empty());
        for (v, kind) in [(3, "order_routed"), (4, "order_partially_filled"), (5, "order_filled"), (6, "order_canceled"), (7, "order_rejected"), (8, "order_expired")] {
            event(&pool, o, v, kind).await;
        }
        assert_eq!(queued(&pool, &s.code).await.len(), 6);
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn the_row_and_its_event_commit_or_roll_back_together() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, Some(&[p])).await;
        let o = order(&pool, p).await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO order_event (order_id, version, event_id, event_type) VALUES ($1, 1, $2, 'order_filled')")
            .bind(o)
            .bind(Uuid::new_v4())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert!(queued(&pool, &s.code).await.is_empty(), "no phantom row");
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn deleting_a_session_deletes_its_queue() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, Some(&[p])).await;
        let o = order(&pool, p).await;
        event(&pool, o, 1, "order_filled").await;
        assert!(delete(&pool, &s.code).await.unwrap());
        assert!(queued(&pool, &s.code).await.is_empty());
        assert!(!backlog(&pool).await.unwrap().contains_key(&s.code));
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_comp_id_pair_of_a_strategy_is_refused() {
        let pool = dev_pool().await;
        let strategy = seed_strategy(&pool).await;
        let err = create(&pool, &code(), &strategy, "OMS", "pw", &[], None).await.unwrap_err();
        assert!(matches!(err, CreateError::Taken(_)), "{err:?}");
        crate::strategies::test_support::drop_strategy(&pool, &strategy).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_duplicate_pair_is_refused() {
        let pool = dev_pool().await;
        let s = session(&pool, None).await;
        let again = create(&pool, &code(), &s.sender_comp_id, &s.target_comp_id, "pw", &[], None).await;
        assert!(matches!(again, Err(CreateError::Taken(_))));
        let same_code = create(&pool, &s.code, "OTHER", "OMS", "pw", &[], None).await;
        assert!(matches!(same_code, Err(CreateError::Taken(_))));
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn the_password_is_stored_as_a_hash() {
        let pool = dev_pool().await;
        let c = code();
        create(&pool, &c, &c, "OMS", "s3cret", &[], None).await.unwrap();
        let hash: String = sqlx::query_scalar("SELECT password_hash FROM drop_copy WHERE code = $1").bind(&c).fetch_one(&pool).await.unwrap();
        assert!(!hash.contains("s3cret"));
        assert!(crate::strategies::verify_fix_password("s3cret", &hash));
        assert_eq!(get_by_comp_ids(&pool, &c, "OMS").await.unwrap().unwrap().code, c);
        delete(&pool, &c).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn only_a_session_set_change_is_flagged() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, None).await;
        let flag = |u: Option<Updated>| u.unwrap().session_changed;
        assert!(!flag(update(&pool, &s.code, None, None, Some(Some(&[p]))).await.unwrap()), "portfolio edit");
        assert!(!flag(update(&pool, &s.code, Some(true), None, None).await.unwrap()), "enabled unchanged");
        assert!(flag(update(&pool, &s.code, None, Some(&["10.0.0.1".to_string()]), None).await.unwrap()), "addresses");
        assert!(flag(update(&pool, &s.code, Some(false), None, None).await.unwrap()), "enabled flipped");
        delete(&pool, &s.code).await.unwrap();
    }

    /// An event that is mid-commit and a disable do not cross: no row is
    /// left queued for the disabled session.
    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_disable_waits_for_an_event_in_flight() {
        let pool = dev_pool().await;
        let p = portfolio(&pool).await;
        let s = session(&pool, Some(&[p])).await;
        let o = order(&pool, p).await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO order_event (order_id, version, event_id, event_type) VALUES ($1, 1, $2, 'order_filled')")
            .bind(o)
            .bind(Uuid::new_v4())
            .execute(&mut *tx)
            .await
            .unwrap();
        let (pool2, code2) = (pool.clone(), s.code.clone());
        let disable = tokio::spawn(async move { update(&pool2, &code2, Some(false), None, None).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!disable.is_finished(), "the disable waits for the event");
        tx.commit().await.unwrap();
        disable.await.unwrap();
        assert!(queued(&pool, &s.code).await.is_empty());
        delete(&pool, &s.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn a_strategy_may_not_take_a_drop_copy_pair() {
        use crate::strategies::test_support::{create_request, state};
        let pool = dev_pool().await;
        let s = session(&pool, None).await;
        let owner = user(&pool, "trader", "ACTIVE").await;
        let mut req = create_request(portfolio(&pool).await, owner);
        req.sender_comp_id = s.sender_comp_id.clone();
        req.target_comp_id = s.target_comp_id.clone();
        let err = crate::strategies::admin::create_strategy_inner(&pool, req, "test").await.unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);

        // An edit onto the pair is refused too, whichever side it names.
        let code = seed_strategy(&pool).await;
        let st = state(pool.clone());
        let edit = |sender: Option<String>, target: Option<String>| crate::strategies::admin::UpdateStrategy {
            sender_comp_id: sender,
            target_comp_id: target,
            ..Default::default()
        };
        let res = crate::strategies::admin::update_strategy(
            axum::extract::State(st.clone()),
            axum::extract::Path(code.clone()),
            axum::Json(edit(Some(s.sender_comp_id.clone()), Some(s.target_comp_id.clone()))),
        )
        .await;
        assert_eq!(res.unwrap_err().status(), axum::http::StatusCode::CONFLICT);
        // The strategy keeps target "OMS": naming only the sender hits the pair.
        let res = crate::strategies::admin::update_strategy(
            axum::extract::State(st),
            axum::extract::Path(code.clone()),
            axum::Json(edit(Some(s.sender_comp_id.clone()), None)),
        )
        .await;
        assert_eq!(res.unwrap_err().status(), axum::http::StatusCode::CONFLICT);
        crate::strategies::test_support::drop_strategy(&pool, &code).await;
        delete(&pool, &s.code).await.unwrap();
    }
}
