//! The stored split plan of a block order.

use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::split::{Leg, Mode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub order_id: Uuid,
    pub mode: Mode,
    pub status: PlanStatus,
    pub reason: Option<String>,
    /// In `position` order.
    pub legs: Vec<Leg>,
}

/// Store a pending plan with its legs. Call it in the order's transaction.
pub async fn save_plan(
    tx: &mut PgConnection,
    order_id: Uuid,
    mode: Mode,
    legs: &[Leg],
    created_by: Uuid,
) -> Result<(), sqlx::Error> {
    if legs.iter().any(|l| !l.weight.is_finite()) {
        return Err(sqlx::Error::Protocol("plan weight is not finite".into()));
    }
    sqlx::query("INSERT INTO allocation_plan (order_id, mode, created_by) VALUES ($1, $2, $3)")
        .bind(order_id)
        .bind(mode.as_str())
        .bind(created_by)
        .execute(&mut *tx)
        .await?;
    for (position, leg) in legs.iter().enumerate() {
        sqlx::query(
            "INSERT INTO allocation_plan_leg (order_id, portfolio_id, weight, residual, position) \
             VALUES ($1, $2, $3::float8::numeric, $4, $5)",
        )
        .bind(order_id)
        .bind(leg.portfolio_id)
        .bind(leg.weight)
        .bind(leg.residual)
        .bind(position as i32)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

pub async fn load_plan(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Plan>, sqlx::Error> {
    load(conn, order_id, "").await
}

/// Like `load_plan`, but takes the plan row `FOR UPDATE`.
pub async fn load_plan_locked(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Plan>, sqlx::Error> {
    load(conn, order_id, " FOR UPDATE").await
}

async fn load(conn: &mut PgConnection, order_id: Uuid, lock: &str) -> Result<Option<Plan>, sqlx::Error> {
    let head = sqlx::query(&format!("SELECT mode, status, reason FROM allocation_plan WHERE order_id = $1{lock}"))
        .bind(order_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(head) = head else { return Ok(None) };
    let mode: String = head.get("mode");
    let status: String = head.get("status");
    let rows = sqlx::query(
        "SELECT portfolio_id, weight::float8 AS weight, residual FROM allocation_plan_leg \
         WHERE order_id = $1 ORDER BY position",
    )
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?;
    let legs = rows
        .iter()
        .map(|r| Leg { portfolio_id: r.get("portfolio_id"), weight: r.get("weight"), residual: r.get("residual") })
        .collect();
    Ok(Some(Plan {
        order_id,
        mode: Mode::parse(&mode).ok_or_else(|| sqlx::Error::Decode(format!("bad plan mode {mode}").into()))?,
        status: match status.as_str() {
            "pending" => PlanStatus::Pending,
            "done" => PlanStatus::Done,
            "failed" => PlanStatus::Failed,
            other => return Err(sqlx::Error::Decode(format!("bad plan status {other}").into())),
        },
        reason: head.get("reason"),
        legs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::test_support as t;
    use sqlx::{Connection, PgPool};

    /// An order in a fresh portfolio, and `n` portfolios for legs.
    async fn seed(pool: &PgPool, n: usize) -> (Uuid, Vec<Uuid>) {
        let pf = t::portfolio(pool).await;
        let principal = t::user(pool, "viewer", "ACTIVE").await;
        let account = t::seed_account(pool, pf).await;
        let connection: String =
            sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(pool).await.unwrap();
        let order = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version) \
             VALUES ($1, 'test', $2, $3, $4, $5, '1', 'buy', 'limit', 'gtc', 1, 10, 10, 0, 'submitted', 0)",
        )
        .bind(order)
        .bind(principal)
        .bind(pf)
        .bind(account)
        .bind(connection)
        .execute(pool)
        .await
        .unwrap();
        let mut legs = Vec::new();
        for _ in 0..n {
            legs.push(t::portfolio(pool).await);
        }
        (order, legs)
    }

    fn leg(portfolio_id: Uuid, weight: f64, residual: bool) -> Leg {
        Leg { portfolio_id, weight, residual }
    }

    #[tokio::test]
    #[ignore]
    async fn plan_round_trips_with_leg_order() {
        let pool = t::dev_pool().await;
        let (order, p) = seed(&pool, 3).await;
        let legs = [leg(p[2], 0.5, false), leg(p[0], 0.25, false), leg(p[1], 0.25, true)];
        let mut conn = pool.acquire().await.unwrap();
        save_plan(&mut conn, order, Mode::Percent, &legs, Uuid::new_v4()).await.unwrap();
        let plan = load_plan(&mut conn, order).await.unwrap().unwrap();
        assert_eq!(plan.mode, Mode::Percent);
        assert_eq!(plan.status, PlanStatus::Pending);
        assert_eq!(plan.reason, None);
        let got: Vec<_> = plan.legs.iter().map(|l| (l.portfolio_id, l.weight, l.residual)).collect();
        assert_eq!(got, vec![(p[2], 0.5, false), (p[0], 0.25, false), (p[1], 0.25, true)]);
        let locked = load_plan_locked(&mut conn, order).await.unwrap().unwrap();
        assert_eq!(locked.legs.len(), 3);
        assert!(load_plan(&mut conn, Uuid::new_v4()).await.unwrap().is_none());
    }

    #[tokio::test]
    #[ignore]
    async fn one_residual_per_plan() {
        let pool = t::dev_pool().await;
        let (order, p) = seed(&pool, 2).await;
        let legs = [leg(p[0], 1.0, true), leg(p[1], 1.0, true)];
        let mut conn = pool.acquire().await.unwrap();
        assert!(save_plan(&mut conn, order, Mode::Weight, &legs, Uuid::new_v4()).await.is_err());
    }

    #[tokio::test]
    #[ignore]
    async fn a_missing_portfolio_is_refused() {
        let pool = t::dev_pool().await;
        let (order, _) = seed(&pool, 0).await;
        let legs = [leg(Uuid::new_v4(), 1.0, false)];
        let mut conn = pool.acquire().await.unwrap();
        assert!(save_plan(&mut conn, order, Mode::Fixed, &legs, Uuid::new_v4()).await.is_err());
    }

    #[tokio::test]
    #[ignore]
    async fn allocation_fee_needs_its_order_fee() {
        let pool = t::dev_pool().await;
        let (order, p) = seed(&pool, 2).await;
        let insert = "INSERT INTO allocation_fee (order_id, fee_id, to_portfolio_id, from_portfolio_id, instrument_id, amount, currency) \
                      VALUES ($1, 'f1', $2, $3, '1', 0.5, 'USD')";
        let bad = sqlx::query(insert).bind(order).bind(p[0]).bind(p[1]).execute(&pool).await;
        assert!(bad.is_err());
        sqlx::query(
            "INSERT INTO order_fee (order_id, fee_id, portfolio_id, instrument_id, amount, currency, effect) \
             VALUES ($1, 'f1', $2, '1', 1, 'USD', 'quote')",
        )
        .bind(order)
        .bind(p[1])
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(insert).bind(order).bind(p[0]).bind(p[1]).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore]
    async fn bad_values_are_refused() {
        let pool = t::dev_pool().await;
        let (order, p) = seed(&pool, 1).await;
        let mut conn = pool.acquire().await.unwrap();
        for w in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut tx = conn.begin().await.unwrap();
            let r = save_plan(&mut tx, order, Mode::Weight, &[leg(p[0], w, false)], Uuid::new_v4()).await;
            assert!(r.is_err(), "weight {w}");
        }
        let bad = |mode: &'static str, status: &'static str| {
            sqlx::query("INSERT INTO allocation_plan (order_id, mode, status) VALUES ($1, $2, $3)")
                .bind(order)
                .bind(mode)
                .bind(status)
        };
        assert!(bad("bogus", "pending").execute(&pool).await.is_err());
        assert!(bad("fixed", "bogus").execute(&pool).await.is_err());
    }

    #[tokio::test]
    #[ignore]
    async fn a_second_plan_for_an_order_is_refused() {
        let pool = t::dev_pool().await;
        let (order, p) = seed(&pool, 1).await;
        let legs = [leg(p[0], 1.0, false)];
        let mut conn = pool.acquire().await.unwrap();
        save_plan(&mut conn, order, Mode::Weight, &legs, Uuid::new_v4()).await.unwrap();
        assert!(save_plan(&mut conn, order, Mode::Weight, &legs, Uuid::new_v4()).await.is_err());
    }
}
