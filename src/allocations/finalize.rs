//! Allocate a finished block order once, and split its fees.
//! `finalize` runs when the block is terminal. `sweep` finds any that a poke missed.
//! The plan row (`FOR UPDATE`, status `pending`) makes sure only one finalizer books.
//! Lock order is the same as for a fill: order row, plan row, then positions (sorted).

use std::time::Duration;

use sqlx::{PgConnection, PgPool};
use tracing::{error, info};
use uuid::Uuid;

use super::apply::{apply, load_block, ApplyError, Block};
use super::plan::{load_plan_locked, PlanStatus};
use super::split::{residual_index, split_fee, split_qty, to_units, Leg};
use crate::alerts::{self, NewAlert};
use crate::app_state::AppState;
use crate::event_bus::{publish_transfer, EventBus};
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::risk_watch::Poke;

const TICK: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum Outcome {
    Done,
    NothingToDo,
    NotTerminal,
    Failed(String),
}

/// Allocate one block order if it is terminal and its plan is pending.
/// Any error but a database one fails the plan: nothing is booked and an alert is raised.
pub async fn finalize(pool: &PgPool, bus: &EventBus, order_id: Uuid) -> Result<Outcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(block) = load_block(&mut tx, order_id).await? else { return Ok(Outcome::NothingToDo) };
    let Some(plan) = load_plan_locked(&mut tx, order_id).await? else { return Ok(Outcome::NothingToDo) };
    if plan.status != PlanStatus::Pending {
        return Ok(Outcome::NothingToDo);
    }
    if !block.status.is_terminal() {
        return Ok(Outcome::NotTerminal);
    }
    let result = book(&mut tx, &block, &plan.legs).await;
    match result {
        Ok(created) => {
            sqlx::query("UPDATE allocation_plan SET status = 'done', allocated_at = now() WHERE order_id = $1")
                .bind(order_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            let targets: Vec<Uuid> = created.iter().map(|c| c.to_portfolio_id).collect();
            if !targets.is_empty() {
                publish_transfer(bus, block.portfolio_id, &targets, &block.instrument_id);
            }
            Ok(Outcome::Done)
        }
        Err(ApplyError::Db(e)) => Err(e),
        Err(e) => {
            tx.rollback().await?;
            let reason = format!("{e:?}");
            fail(pool, &block, &reason).await?;
            Ok(Outcome::Failed(reason))
        }
    }
}

/// Split the fills and the quote fees. Runs in the caller's transaction.
async fn book(
    tx: &mut PgConnection,
    block: &Block,
    legs: &[Leg],
) -> Result<Vec<super::apply::Created>, ApplyError> {
    if block.cum_qty <= 0.0 {
        return Ok(Vec::new());
    }
    let qtys = split_qty(block.cum_qty, block.lot, legs).map_err(|_| ApplyError::BadPart)?;
    let parts: Vec<(Uuid, f64)> =
        legs.iter().zip(&qtys).filter(|(_, q)| to_units(**q) > 0).map(|(l, q)| (l.portfolio_id, *q)).collect();
    let created = apply(tx, block, &parts).await?;
    split_fees(tx, block, legs).await?;
    Ok(created)
}

/// Move each quote fee that has no shares yet from staging to the children,
/// in proportion to what each child got. The residual leg takes the rest.
/// Other fees stay on staging. Returns how many fees it split.
async fn split_fees(tx: &mut PgConnection, block: &Block, legs: &[Leg]) -> Result<usize, ApplyError> {
    let given: Vec<(Uuid, f64)> = sqlx::query_as("SELECT to_portfolio_id, qty::float8 FROM allocation WHERE order_id = $1")
        .bind(block.order_id)
        .fetch_all(&mut *tx)
        .await?;
    let qtys: Vec<f64> = legs
        .iter()
        .map(|l| {
            let units: i128 = given.iter().filter(|g| g.0 == l.portfolio_id).map(|g| to_units(g.1)).sum();
            super::split::from_units(units)
        })
        .collect();
    if qtys.iter().all(|q| *q == 0.0) {
        return Ok(0);
    }
    let fees: Vec<(String, f64, String)> = sqlx::query_as(
        "SELECT fee_id, amount::float8, currency FROM order_fee f \
         WHERE order_id = $1 AND effect = 'quote' AND amount <> 0 \
           AND NOT EXISTS (SELECT 1 FROM allocation_fee a WHERE a.order_id = f.order_id AND a.fee_id = f.fee_id) \
         ORDER BY fee_id",
    )
    .bind(block.order_id)
    .fetch_all(&mut *tx)
    .await?;
    let residual = residual_index(legs);
    for (fee_id, amount, currency) in &fees {
        let shares = split_fee(*amount, &qtys, residual).map_err(|_| ApplyError::BadPart)?;
        for (leg, share) in legs.iter().zip(shares) {
            if to_units(share) == 0 {
                continue;
            }
            sqlx::query(
                "INSERT INTO allocation_fee (order_id, fee_id, to_portfolio_id, from_portfolio_id, instrument_id, amount, currency) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(block.order_id)
            .bind(fee_id)
            .bind(leg.portfolio_id)
            .bind(block.portfolio_id)
            .bind(&block.instrument_id)
            .bind(share)
            .bind(currency)
            .execute(&mut *tx)
            .await?;
            crate::positions::persist_fee_transfer(tx, block.portfolio_id, leg.portfolio_id, &block.instrument_id, share).await?;
        }
    }
    Ok(fees.len())
}

/// Raise one alert for the block, once per `dedupe_key`.
async fn alert(pool: &PgPool, block_order: Uuid, portfolio_id: Uuid, instrument_id: &str, key: &str, reason: &str) -> Result<(), sqlx::Error> {
    alerts::raise(
        pool,
        NewAlert {
            kind: alerts::ALLOCATION_FAILED,
            portfolio_id,
            instrument_id: instrument_id.parse().ok(),
            dedupe_key: format!("{key}:{block_order}"),
            payload: serde_json::json!({ "order_id": block_order, "reason": reason }),
        },
    )
    .await?;
    Ok(())
}

/// Raise the alert first, then mark the plan failed. If the mark fails, the next sweep
/// tries again, and the alert is deduped. So a failed plan always has its alert.
async fn fail(pool: &PgPool, block: &Block, reason: &str) -> Result<(), sqlx::Error> {
    alert(pool, block.order_id, block.portfolio_id, &block.instrument_id, "allocation_failed", reason).await?;
    sqlx::query("UPDATE allocation_plan SET status = 'failed', reason = $2 WHERE order_id = $1 AND status = 'pending'")
        .bind(block.order_id)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
}

/// Split the fees that came after the allocation, for a `done` plan.
pub async fn split_new_fees(pool: &PgPool, bus: &EventBus, order_id: Uuid) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(block) = load_block(&mut tx, order_id).await? else { return Ok(0) };
    let Some(plan) = load_plan_locked(&mut tx, order_id).await? else { return Ok(0) };
    if plan.status != PlanStatus::Done {
        return Ok(0);
    }
    let n = match split_fees(&mut tx, &block, &plan.legs).await {
        Ok(n) => n,
        Err(ApplyError::Db(e)) => return Err(e),
        Err(e) => {
            // The plan stays done. One alert says the fee needs a look.
            drop(tx);
            let reason = format!("fee split failed: {e:?}");
            alert(pool, order_id, block.portfolio_id, &block.instrument_id, "allocation_fee_failed", &reason).await?;
            return Ok(0);
        }
    };
    tx.commit().await?;
    if n > 0 {
        let targets: Vec<Uuid> = plan.legs.iter().map(|l| l.portfolio_id).collect();
        publish_transfer(bus, block.portfolio_id, &targets, &block.instrument_id);
    }
    Ok(n)
}

/// Finalize every pending plan whose order is terminal, then split late fees.
/// It finds its work in the database, so a lost poke or a restart costs nothing.
/// One bad order does not stop the others. Returns how many orders it touched.
pub async fn sweep(pool: &PgPool, bus: &EventBus) -> Result<usize, sqlx::Error> {
    sweep_only(pool, bus, None).await
}

/// Like `sweep`, but only for the given orders (`None`: all). Tests use it to stay apart.
pub async fn sweep_only(pool: &PgPool, bus: &EventBus, only: Option<&[Uuid]>) -> Result<usize, sqlx::Error> {
    let pending: Vec<Uuid> = sqlx::query_scalar(
        "SELECT p.order_id FROM allocation_plan p JOIN order_state o ON o.order_id = p.order_id \
         WHERE p.status = 'pending' AND o.status IN ('filled', 'canceled', 'rejected', 'expired') \
           AND ($1::uuid[] IS NULL OR p.order_id = ANY($1)) \
         ORDER BY p.created_at, p.order_id",
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    let mut touched = 0;
    for order_id in pending {
        match finalize(pool, bus, order_id).await {
            Ok(Outcome::Done) => touched += 1,
            Ok(Outcome::Failed(reason)) => {
                error!(%order_id, %reason, "allocation failed");
                touched += 1;
            }
            Ok(_) => {}
            Err(e) => error!(%order_id, error = %e, "allocation: finalize failed"),
        }
    }
    let late: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT p.order_id FROM allocation_plan p JOIN order_fee f ON f.order_id = p.order_id \
         WHERE p.status = 'done' AND f.effect = 'quote' AND f.amount <> 0 \
           AND EXISTS (SELECT 1 FROM allocation a WHERE a.order_id = p.order_id) \
           AND NOT EXISTS (SELECT 1 FROM allocation_fee a WHERE a.order_id = f.order_id AND a.fee_id = f.fee_id) \
           AND ($1::uuid[] IS NULL OR p.order_id = ANY($1))",
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    for order_id in late {
        match split_new_fees(pool, bus, order_id).await {
            Ok(n) => touched += usize::from(n > 0),
            Err(e) => error!(%order_id, error = %e, "allocation: fee split failed"),
        }
    }
    // A fill after the allocation is not allocated by itself. Say so, once.
    // (An observed order, or a filled order the venue reopens, still takes fills.)
    // Only plans allocated in the last 7 days: older ones are settled, and the scan stays small.
    let late: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT p.order_id, o.portfolio_id, o.instrument_id FROM allocation_plan p JOIN order_state o ON o.order_id = p.order_id \
         WHERE p.status = 'done' AND p.allocated_at > now() - interval '7 days' \
           AND ($1::uuid[] IS NULL OR p.order_id = ANY($1)) \
           AND o.cum_qty > COALESCE((SELECT sum(a.qty) FROM allocation a WHERE a.order_id = p.order_id), 0)",
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    for (order_id, portfolio_id, instrument_id) in late {
        if let Err(e) = alert(pool, order_id, portfolio_id, &instrument_id, "allocation_late_fill", "late fill not allocated").await {
            error!(%order_id, error = %e, "allocation: late fill alert failed");
        }
    }
    Ok(touched)
}

/// Run for good. A panic ends the task, so restart it after a short wait.
pub async fn supervise(state: AppState, poke: Poke) {
    loop {
        match tokio::spawn(run(state.clone(), poke.clone())).await {
            Ok(()) => return,
            Err(e) => {
                error!(error = %e, "allocation sweep stopped; restarting in 5 s");
                registry::panicked(JOB.name, &e.to_string());
            }
        }
        tokio::time::sleep(TICK).await;
    }
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "allocation_finalize",
    title: "Allocation",
    description: "Splits filled block orders over their allocation plans.",
    schedule: Schedule::OnEvent { fallback: TICK },
};

fn pass_of(result: Result<usize, String>) -> Pass {
    match result {
        Ok(0) => Pass::Idle,
        Ok(n) => Pass::done(format!("{n} orders allocated")),
        Err(e) => Pass::failed(e),
    }
}

/// Sweep at once (a restart must not wait), then on each poke or tick.
pub async fn run(state: AppState, poke: Poke) {
    registry::register(&JOB);
    loop {
        registry::run(JOB.name, || async {
            let result = sweep(state.pool(), state.event_bus()).await;
            match &result {
                Ok(0) => {}
                Ok(n) => info!(orders = n, "allocation sweep"),
                Err(e) => error!(error = %e, "allocation sweep failed"),
            }
            pass_of(result.map_err(|e| e.to_string()))
        })
        .await;
        poke.wait(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocations::plan::save_plan;
    use crate::allocations::split::{Leg, Mode};
    use crate::execution::tests::{remove_seeded, seeded_order};
    use crate::handlers::tests::test_pool;

    #[test]
    fn finalize_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok(0)), Pass::Idle);
        assert_eq!(pass_of(Ok(3)), Pass::Done("3 orders allocated".into()));
        assert_eq!(pass_of(Err("db down".to_string())), Pass::Failed("db down".into()));
    }

    struct Seed {
        order: Uuid,
        staging: Uuid,
        instrument: String,
        kids: Vec<Uuid>,
    }

    /// A block of `qty` at `px` in `status`, with its fills on staging, and a plan of `n` equal legs.
    async fn seed(pool: &PgPool, side: &str, status: &str, qty: f64, px: Option<f64>, n: usize) -> Seed {
        let (order, staging, instrument) = seeded_order(pool, 0).await;
        sqlx::query("UPDATE order_state SET side = $2, status = $3, cum_qty = $4, avg_px = $5 WHERE order_id = $1")
            .bind(order)
            .bind(side)
            .bind(status)
            .bind(qty)
            .bind(px)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE instrument SET lot_size = 1 WHERE id::text = $1").bind(&instrument).execute(pool).await.unwrap();
        if qty > 0.0 {
            let signed = if side == "buy" { qty } else { -qty };
            sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, $3, $4, 0)")
                .bind(staging)
                .bind(&instrument)
                .bind(signed)
                .bind(px.unwrap_or(0.0))
                .execute(pool)
                .await
                .unwrap();
        }
        let mut kids = Vec::new();
        let mut legs = Vec::new();
        for i in 0..n {
            let p = crate::strategies::test_support::portfolio(pool).await;
            kids.push(p);
            legs.push(Leg { portfolio_id: p, weight: 1.0, residual: i == 0 });
        }
        let mut tx = pool.begin().await.unwrap();
        save_plan(&mut tx, order, Mode::Weight, &legs, Uuid::new_v4()).await.unwrap();
        tx.commit().await.unwrap();
        Seed { order, staging, instrument, kids }
    }

    /// Make the block terminal. Seed everything else first: a sweep may finalize it at once.
    async fn finish(pool: &PgPool, s: &Seed, status: &str) {
        sqlx::query("UPDATE order_state SET status = $2 WHERE order_id = $1").bind(s.order).bind(status).execute(pool).await.unwrap();
    }

    async fn clean(pool: &PgPool, s: &Seed) {
        sqlx::query("DELETE FROM allocation_fee WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM allocation_plan WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        // Any sweep may have alerted on this block, so remove all alerts of its portfolio.
        sqlx::query("DELETE FROM alert WHERE portfolio_id = $1").bind(s.staging).execute(pool).await.unwrap();
        for p in s.kids.iter().chain([&s.staging]) {
            sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(p).execute(pool).await.unwrap();
            sqlx::query("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1").bind(p).execute(pool).await.unwrap();
        }
        remove_seeded(pool, s.order).await;
    }

    async fn status(pool: &PgPool, s: &Seed) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, reason FROM allocation_plan WHERE order_id = $1").bind(s.order).fetch_one(pool).await.unwrap()
    }

    async fn rows(pool: &PgPool, s: &Seed) -> Vec<(Uuid, f64, f64)> {
        sqlx::query_as("SELECT to_portfolio_id, qty::float8, price::float8 FROM allocation WHERE order_id = $1 ORDER BY created_at, id")
            .bind(s.order)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn pos(pool: &PgPool, p: Uuid, inst: &str) -> (f64, f64, f64) {
        sqlx::query_as(
            "SELECT net_qty::float8, avg_cost::float8, realized_pnl::float8 FROM position WHERE portfolio_id = $1 AND instrument_id = $2",
        )
        .bind(p)
        .bind(inst)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or((0.0, 0.0, 0.0))
    }

    async fn fee(pool: &PgPool, s: &Seed, id: &str, amount: f64, effect: &str) {
        sqlx::query(
            "INSERT INTO order_fee (order_id, fee_id, portfolio_id, instrument_id, amount, currency, effect) \
             VALUES ($1, $2, $3, $4, $5, 'USD', $6)",
        )
        .bind(s.order)
        .bind(id)
        .bind(s.staging)
        .bind(&s.instrument)
        .bind(amount)
        .bind(effect)
        .execute(pool)
        .await
        .unwrap();
        if effect == "quote" {
            sqlx::query("UPDATE position SET realized_pnl = realized_pnl - $3 WHERE portfolio_id = $1 AND instrument_id = $2")
                .bind(s.staging)
                .bind(&s.instrument)
                .bind(amount)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    async fn fee_shares(pool: &PgPool, s: &Seed) -> Vec<f64> {
        sqlx::query_scalar("SELECT amount::float8 FROM allocation_fee WHERE order_id = $1 ORDER BY to_portfolio_id")
            .bind(s.order)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn allocated_rows_sum_to_cum_qty() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 7.0, Some(100.0), 3).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let r = rows(&pool, &s).await;
        let st = status(&pool, &s).await;
        clean(&pool, &s).await;
        assert_eq!(st.0, "done");
        assert_eq!(r.len(), 3);
        assert_eq!(r.iter().map(|x| to_units(x.1)).sum::<i128>(), to_units(7.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn every_child_books_at_the_final_avg_px() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 9.0, Some(101.25), 3).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let r = rows(&pool, &s).await;
        let mut kids = Vec::new();
        for k in &s.kids {
            kids.push(pos(&pool, *k, &s.instrument).await);
        }
        clean(&pool, &s).await;
        assert!(r.iter().all(|x| x.2 == 101.25));
        assert!(kids.iter().all(|k| k.1 == 101.25 && k.0 == 3.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn staging_book_ends_flat_with_no_realized_pnl() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 7.0, Some(100.0), 3).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let staging = pos(&pool, s.staging, &s.instrument).await;
        clean(&pool, &s).await;
        assert_eq!((staging.0, staging.2), (0.0, 0.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_sell_block_closes_the_childrens_longs() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "sell", "partially_filled", 4.0, Some(110.0), 1).await;
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 10, 100, 0)")
            .bind(s.kids[0])
            .bind(&s.instrument)
            .execute(&pool)
            .await
            .unwrap();
        finish(&pool, &s, "filled").await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let kid = pos(&pool, s.kids[0], &s.instrument).await;
        let staging = pos(&pool, s.staging, &s.instrument).await;
        clean(&pool, &s).await;
        assert!((kid.0 - 6.0).abs() < 1e-9 && (kid.2 - 40.0).abs() < 1e-9, "{kid:?}");
        assert_eq!((staging.0, staging.2), (0.0, 0.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn two_sweeps_allocate_once() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 7.0, Some(100.0), 3).await;
        let (a, b) = tokio::join!(sweep(&pool, &bus), sweep(&pool, &bus));
        a.unwrap();
        b.unwrap();
        let r = rows(&pool, &s).await;
        let st = status(&pool, &s).await;
        clean(&pool, &s).await;
        assert_eq!(st.0, "done");
        assert_eq!(r.len(), 3);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn finalize_is_idempotent_after_restart() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 7.0, Some(100.0), 3).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let first = rows(&pool, &s).await;
        let again = crate::strategies::test_support::dev_pool().await;
        let out = finalize(&again, &bus, s.order).await.unwrap();
        let second = rows(&pool, &s).await;
        clean(&pool, &s).await;
        assert!(matches!(out, Outcome::NothingToDo), "{out:?}");
        assert_eq!(first.len(), second.len());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn an_open_block_is_not_terminal() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "partially_filled", 7.0, Some(100.0), 2).await;
        let out = finalize(&pool, &bus, s.order).await.unwrap();
        let st = status(&pool, &s).await;
        clean(&pool, &s).await;
        assert!(matches!(out, Outcome::NotTerminal), "{out:?}");
        assert_eq!(st.0, "pending");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn cancel_with_partial_fill_allocates_the_part() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "canceled", 5.0, Some(100.0), 2).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let r = rows(&pool, &s).await;
        let st = status(&pool, &s).await;
        clean(&pool, &s).await;
        assert_eq!(st.0, "done");
        assert_eq!(r.iter().map(|x| to_units(x.1)).sum::<i128>(), to_units(5.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn cancel_with_no_fill_is_done_with_no_rows() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "canceled", 0.0, None, 2).await;
        let out = finalize(&pool, &bus, s.order).await.unwrap();
        let r = rows(&pool, &s).await;
        let st = status(&pool, &s).await;
        clean(&pool, &s).await;
        assert!(matches!(out, Outcome::Done | Outcome::NothingToDo), "{out:?}");
        assert_eq!(st.0, "done");
        assert!(r.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn failed_allocation_books_nothing_and_alerts() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "partially_filled", 7.0, Some(100.0), 3).await;
        sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(s.staging).execute(&pool).await.unwrap();
        finish(&pool, &s, "filled").await;
        finalize(&pool, &bus, s.order).await.unwrap();
        finalize(&pool, &bus, s.order).await.unwrap();
        let r = rows(&pool, &s).await;
        let st = status(&pool, &s).await;
        let alerts: i64 = sqlx::query_scalar("SELECT count(*) FROM alert WHERE dedupe_key = $1 AND kind = 'ALLOCATION_FAILED'")
            .bind(format!("allocation_failed:{}", s.order))
            .fetch_one(&pool)
            .await
            .unwrap();
        clean(&pool, &s).await;
        assert_eq!(st.0, "failed");
        assert!(st.1.is_some());
        assert!(r.is_empty());
        assert_eq!(alerts, 1);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn fees_split_to_the_total_and_move_realized_pnl() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "partially_filled", 7.0, Some(100.0), 3).await;
        fee(&pool, &s, "f1", 3.5, "quote").await;
        finish(&pool, &s, "filled").await;
        finalize(&pool, &bus, s.order).await.unwrap();
        let shares = fee_shares(&pool, &s).await;
        let staging = pos(&pool, s.staging, &s.instrument).await;
        let mut kid_pnl = 0.0;
        for k in &s.kids {
            kid_pnl += pos(&pool, *k, &s.instrument).await.2;
        }
        clean(&pool, &s).await;
        assert_eq!(shares.len(), 3);
        assert!((shares.iter().sum::<f64>() - 3.5).abs() < 1e-9);
        assert!(staging.2.abs() < 1e-9, "{staging:?}");
        assert!((kid_pnl + 3.5).abs() < 1e-9, "{kid_pnl}");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn late_fee_after_allocation_is_split_once() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 7.0, Some(100.0), 3).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        fee(&pool, &s, "late", 1.0, "quote").await;
        sweep_only(&pool, &bus, Some(&[s.order])).await.unwrap();
        sweep_only(&pool, &bus, Some(&[s.order])).await.unwrap();
        let shares = fee_shares(&pool, &s).await;
        let staging = pos(&pool, s.staging, &s.instrument).await;
        clean(&pool, &s).await;
        assert_eq!(shares.len(), 3);
        assert!((shares.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        assert!(staging.2.abs() < 1e-9, "{staging:?}");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn base_fee_stays_on_staging() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "partially_filled", 7.0, Some(100.0), 3).await;
        fee(&pool, &s, "b1", 0.01, "base").await;
        finish(&pool, &s, "filled").await;
        finalize(&pool, &bus, s.order).await.unwrap();
        sweep_only(&pool, &bus, Some(&[s.order])).await.unwrap();
        let shares = fee_shares(&pool, &s).await;
        clean(&pool, &s).await;
        assert!(shares.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_late_fill_after_done_raises_one_alert() {
        let pool = test_pool().await;
        let bus = EventBus::new();
        let s = seed(&pool, "buy", "filled", 7.0, Some(100.0), 3).await;
        finalize(&pool, &bus, s.order).await.unwrap();
        sqlx::query("UPDATE order_state SET cum_qty = 8 WHERE order_id = $1").bind(s.order).execute(&pool).await.unwrap();
        sweep_only(&pool, &bus, Some(&[s.order])).await.unwrap();
        sweep_only(&pool, &bus, Some(&[s.order])).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM alert WHERE dedupe_key = $1")
            .bind(format!("allocation_late_fill:{}", s.order))
            .fetch_one(&pool)
            .await
            .unwrap();
        let r = rows(&pool, &s).await;
        sqlx::query("DELETE FROM alert WHERE dedupe_key = $1").bind(format!("allocation_late_fill:{}", s.order)).execute(&pool).await.unwrap();
        clean(&pool, &s).await;
        assert_eq!(n, 1);
        assert_eq!(r.len(), 3);
    }
}
