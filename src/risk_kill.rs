//! Kill and resume with scopes. A kill sets the halt first, then cancels,
//! then (if asked) flattens. Cancel failures are collected, never fatal.
//! Strategy FIX sessions and strategy states are not touched.
//!
//! Locks: a state change locks one portfolio row FOR UPDATE and nothing else,
//! like the watcher. Order entry holds the row FOR SHARE first and its other
//! locks after, so a change waits for orders in flight and cannot deadlock.

use axum::http::StatusCode;
use chrono::Utc;
use risk::TradingState;
use sqlx::Row;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::handlers::{forbidden, internal, ApiError};
use crate::portfolio_risk;
use crate::risk_watch;
use crate::strategies::control::{self, FlattenPlan};
use crate::strategies::session;

/// Price band for a flatten order when no strategy gives one.
const FLATTEN_BAND_PCT: f64 = 5.0;

/// Orders that still work.
const OPEN: &str = "('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval')";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillScope {
    /// The actor's own orders; the person is halted.
    Own,
    /// Every portfolio the actor manages.
    Managed,
    /// Every portfolio (admin only).
    All,
}

#[derive(Clone, Copy, Debug)]
pub struct Actor {
    pub principal_id: Uuid,
    pub is_admin: bool,
}

#[derive(Debug, Default, serde::Serialize, utoipa::ToSchema)]
pub struct KillReport {
    pub cancelled: u32,
    /// Cancels, listings and halts that failed.
    pub cancel_failures: Vec<String>,
    pub flatten_sent: u32,
    /// Positions that got no flatten order, each with its reason.
    pub flatten_failures: Vec<String>,
    pub halted_portfolios: Vec<Uuid>,
    pub halted_principal: Option<Uuid>,
    /// Codes of the strategies the actor owns that an `own` kill halted.
    pub halted_strategies: Vec<String>,
    /// Orders that got a cancel in this kill. A later pass of the same kill skips them.
    #[serde(skip)]
    pub(crate) asked: std::collections::HashSet<Uuid>,
}

#[derive(Clone, Copy, Debug)]
pub enum ResumeTarget {
    Portfolio(Uuid),
    Principal(Uuid),
    All,
}

/// Make a portfolio at least as strict as `target` inside the caller's
/// transaction, and log it with the actor. No change: no event.
pub(crate) async fn tighten_in(
    tx: &mut sqlx::PgConnection,
    actor: &Actor,
    portfolio_id: Uuid,
    target: TradingState,
    detail: &str,
) -> Result<(), ApiError> {
    let fail = |e| internal("failed to set the portfolio state", e);
    let (current, old) = lock_state(tx, portfolio_id).await.map_err(fail)?;
    if current.strictest(target) == current {
        return Ok(());
    }
    let label = if actor.is_admin { "admin" } else { "pm" };
    portfolio_risk::set_state(tx, portfolio_id, target, Some(wider(old.as_deref(), label))).await.map_err(fail)?;
    sqlx::query("INSERT INTO risk_event (actor_principal_id, action, scope, portfolio_id, detail) VALUES ($1, 'kill', $2, $3, $4)")
        .bind(actor.principal_id)
        .bind(label)
        .bind(portfolio_id)
        .bind(detail)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
    Ok(())
}

/// May the actor lift a state set with `state_scope`? `manages` says the
/// actor is a pm of that portfolio. Only an admin lifts an admin kill.
pub fn can_resume(actor: &Actor, manages: bool, state_scope: Option<&str>) -> bool {
    actor.is_admin || (manages && matches!(state_scope, Some("pm" | "limit" | "manual")))
}

/// Width of a scope: a wider one is harder to lift.
fn rank(scope: &str) -> u8 {
    match scope {
        "limit" => 0,
        "manual" => 1,
        "pm" => 2,
        _ => 3,
    }
}

fn bad_request(message: &str) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.to_string() }
}

/// The actor as a caller of the order path. The audit trail names the person.
async fn actor_auth(state: &AppState, actor: &Actor) -> Result<AuthContext, ApiError> {
    let code: String = sqlx::query_scalar("SELECT code FROM principal WHERE id = $1")
        .bind(actor.principal_id)
        .fetch_one(state.pool())
        .await
        .map_err(|e| internal("failed to read the actor", e))?;
    Ok(AuthContext::machine(actor.principal_id, code))
}

/// Read a portfolio's state and scope under its row lock.
pub(crate) async fn lock_state(tx: &mut sqlx::PgConnection, portfolio_id: Uuid) -> Result<(TradingState, Option<String>), sqlx::Error> {
    let row = sqlx::query("SELECT trading_state, state_scope FROM portfolio WHERE id = $1 FOR UPDATE")
        .bind(portfolio_id)
        .fetch_one(&mut *tx)
        .await?;
    Ok((portfolio_risk::parse_state(&row.get::<String, _>("trading_state"))?, row.get("state_scope")))
}

/// The wider of the old scope and the new one.
fn wider<'a>(old: Option<&'a str>, new: &'a str) -> &'a str {
    match old {
        Some(old) if rank(old) >= rank(new) => old,
        _ => new,
    }
}

/// Make the portfolio at least as strict as `target`. Never loosens.
pub(crate) async fn tighten(state: &AppState, portfolio_id: Uuid, target: TradingState, scope: &str) -> Result<(), ApiError> {
    let fail = |e| internal("failed to set the portfolio state", e);
    let mut tx = state.pool().begin().await.map_err(fail)?;
    let (current, old) = lock_state(&mut tx, portfolio_id).await.map_err(fail)?;
    let scope = wider(old.as_deref(), scope);
    portfolio_risk::set_state(&mut tx, portfolio_id, current.strictest(target), Some(scope)).await.map_err(fail)?;
    tx.commit().await.map_err(fail)
}

/// Does the actor manage the portfolio (pm role there)?
async fn manages(pool: &sqlx::PgPool, actor: &Actor, portfolio_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM portfolio_access WHERE principal_id = $1 AND portfolio_id = $2 AND role_code = 'pm')",
    )
    .bind(actor.principal_id)
    .bind(portfolio_id)
    .fetch_one(pool)
    .await
}

/// Step a portfolio to Reducing so flatten orders pass the gate. This may
/// loosen Halted to Reducing, so it is a resume in kind: the actor needs the
/// right to lift the old state. The scope stays the wider of old and new.
async fn open_for_flatten(state: &AppState, actor: &Actor, portfolio_id: Uuid, scope: &str) -> Result<(), ApiError> {
    let fail = |e| internal("failed to set the portfolio state", e);
    let manages = manages(state.pool(), actor, portfolio_id).await.map_err(fail)?;
    let mut tx = state.pool().begin().await.map_err(fail)?;
    let (current, old) = lock_state(&mut tx, portfolio_id).await.map_err(fail)?;
    if current != TradingState::Active && !can_resume(actor, manages, old.as_deref()) {
        return Err(forbidden());
    }
    portfolio_risk::set_state(&mut tx, portfolio_id, TradingState::Reducing, Some(wider(old.as_deref(), scope))).await.map_err(fail)?;
    tx.commit().await.map_err(fail)
}

/// Open orders to cancel: the person's (Own) or those of the portfolios,
/// and the blocks that have one of the portfolios as a child.
/// An algo child is left out while its parent is open: the parent's cancel asks the venue for it.
/// An orphan (the parent is closed) is listed.
/// Legs of a roll are left out (a bracket or OCO leg is not a roll leg): cancelling the parent cancels its open legs
/// (order_entry::cancel_checked, local path; a venue-routed roll is one order).
async fn open_orders(state: &AppState, owner: Option<Uuid>, portfolios: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
    match owner {
        Some(principal) => {
            sqlx::query_scalar(&format!(
                "SELECT order_id FROM order_state WHERE principal_id = $1 AND status IN {OPEN} AND (parent_order_id IS NULL OR contingency IS NOT NULL) \
                 AND (contingency IS DISTINCT FROM 'algo' \
                      OR (NOT EXISTS (SELECT 1 FROM order_state p WHERE p.order_id = order_state.parent_order_id AND p.status IN {OPEN})))"
            ))
            .bind(principal)
            .fetch_all(state.pool())
            .await
        }
        // Also the open blocks that name one of the portfolios as a child.
        None => {
            sqlx::query_scalar(&format!(
                "SELECT order_id FROM order_state WHERE status IN {OPEN} AND (parent_order_id IS NULL OR contingency IS NOT NULL) \
                 AND (contingency IS DISTINCT FROM 'algo' \
                      OR (NOT EXISTS (SELECT 1 FROM order_state p WHERE p.order_id = order_state.parent_order_id AND p.status IN {OPEN}))) \
                 AND (portfolio_id = ANY($1) OR order_id IN (SELECT order_id FROM allocation_plan_leg WHERE portfolio_id = ANY($1)))"
            ))
            .bind(portfolios)
            .fetch_all(state.pool())
            .await
        }
    }
}

/// List and cancel. Errors go in the report; the kill goes on.
async fn cancel_open(state: &AppState, who: &AuthContext, owner: Option<Uuid>, portfolios: &[Uuid], report: &mut KillReport) {
    match open_orders(state, owner, portfolios).await {
        Ok(ids) => {
            let (cancelled, failures) = control::cancel_each(state, who, ids, "kill switch", false, &mut report.asked).await;
            report.cancelled += cancelled as u32;
            report.cancel_failures.extend(failures);
        }
        Err(e) => report.cancel_failures.push(format!("could not list open orders: {e}")),
    }
}

/// Halt (or stop) portfolios or a person, cancel their open orders, and
/// close positions when `flatten`. Once the halt is set, nothing aborts the
/// kill: errors go in the report.
pub async fn kill(state: &AppState, actor: &Actor, scope: KillScope, flatten: bool) -> Result<KillReport, ApiError> {
    if scope == KillScope::Own && flatten {
        return Err(bad_request("flatten_needs_portfolio_scope"));
    }
    if scope == KillScope::All && !actor.is_admin {
        return Err(forbidden());
    }
    let fail = |e| internal("failed to kill", e);
    let mut report = KillReport::default();
    let who = actor_auth(state, actor).await?;

    let (label, state_scope) = match scope {
        KillScope::Own => ("trader", ""),
        KillScope::Managed => ("pm", "pm"),
        KillScope::All => ("admin", "admin"),
    };
    let portfolios: Vec<Uuid> = match scope {
        KillScope::Own => Vec::new(),
        KillScope::Managed => sqlx::query_scalar(
            "SELECT DISTINCT portfolio_id FROM portfolio_access WHERE principal_id = $1 AND role_code = 'pm'",
        )
        .bind(actor.principal_id)
        .fetch_all(state.pool())
        .await
        .map_err(fail)?,
        KillScope::All => sqlx::query_scalar("SELECT id FROM portfolio").fetch_all(state.pool()).await.map_err(fail)?,
    };
    if scope == KillScope::Managed && portfolios.is_empty() {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: "no managed portfolio to kill".into() });
    }
    // Refuse up front when a flatten would need a right the actor lacks.
    if flatten {
        for id in &portfolios {
            let manages = manages(state.pool(), actor, *id).await.map_err(fail)?;
            let (current, old): (String, Option<String>) =
                sqlx::query_as("SELECT trading_state, state_scope FROM portfolio WHERE id = $1").bind(id).fetch_one(state.pool()).await.map_err(fail)?;
            if current != "ACTIVE" && !can_resume(actor, manages, old.as_deref()) {
                return Err(forbidden());
            }
        }
    }

    // The audit row comes before the halt, so a halt never goes unlogged.
    let event: Uuid = sqlx::query_scalar(
        "INSERT INTO risk_event (actor_principal_id, action, scope, target_principal_id, flatten, detail) \
         VALUES ($1, 'kill', $2, $3, $4, $5) RETURNING id",
    )
    .bind(actor.principal_id)
    .bind(label)
    .bind((scope == KillScope::Own).then_some(actor.principal_id))
    .bind(flatten)
    .bind(format!("portfolios: {}", portfolios.iter().map(Uuid::to_string).collect::<Vec<_>>().join(",")))
    .fetch_one(state.pool())
    .await
    .map_err(fail)?;

    // 1. Halt first. Nothing new passes the gate after this.
    if scope == KillScope::Own {
        sqlx::query("INSERT INTO principal_halt (principal_id, halted_by) VALUES ($1, $1) ON CONFLICT DO NOTHING")
            .bind(actor.principal_id)
            .execute(state.pool())
            .await
            .map_err(fail)?;
        report.halted_principal = Some(actor.principal_id);
    }
    let first = if flatten { TradingState::Reducing } else { TradingState::Halted };
    let mut halted = Vec::new();
    for id in &portfolios {
        let done = if flatten { open_for_flatten(state, actor, *id, state_scope).await } else { tighten(state, *id, first, state_scope).await };
        match done {
            Ok(()) => halted.push(*id),
            Err(e) => report.cancel_failures.push(format!("halt {id}: {}", e.message)),
        }
    }
    report.halted_portfolios = halted.clone();

    // 2. Cancel. The Own pass runs again: an order past the gate when the halt
    // landed can still be inserted after the first listing.
    cancel_open(state, &who, (scope == KillScope::Own).then_some(actor.principal_id), &portfolios, &mut report).await;
    if scope == KillScope::Own {
        cancel_open(state, &who, Some(actor.principal_id), &portfolios, &mut report).await;
        halt_owned_strategies(state, actor, &mut report).await;
    }

    // 3. Flatten, then halt for good.
    if flatten {
        for id in &halted {
            // Cancel once more just before the flatten orders go. A small gap
            // stays: an order already past the gate can land after this.
            cancel_open(state, &who, None, &[*id], &mut report).await;
            flatten_portfolio(state, &who, *id, &mut report).await;
        }
    }
    if flatten {
        for id in &halted {
            if let Err(e) = tighten(state, *id, TradingState::Halted, state_scope).await {
                report.cancel_failures.push(format!("halt {id}: {}", e.message));
            }
        }
    }

    if let Err(e) = sqlx::query("UPDATE risk_event SET cancelled = $2 WHERE id = $1")
        .bind(event)
        .bind(report.cancelled as i32)
        .execute(state.pool())
        .await
    {
        tracing::error!(error = %e, "kill: cannot store the cancel count");
    }
    Ok(report)
}

/// Halt each strategy the actor owns and cancel its open orders. A strategy
/// trades as its own principal, so the person's halt does not reach it.
async fn halt_owned_strategies(state: &AppState, actor: &Actor, report: &mut KillReport) {
    let codes: Vec<String> = match sqlx::query_scalar("SELECT code FROM strategy WHERE owner_principal_id = $1 ORDER BY code")
        .bind(actor.principal_id)
        .fetch_all(state.pool())
        .await
    {
        Ok(codes) => codes,
        Err(e) => {
            report.cancel_failures.push(format!("could not list your strategies: {e}"));
            return;
        }
    };
    for code in codes {
        match control::halt_for_kill(state, &code).await {
            Ok(done) => {
                report.cancelled += done.cancelled as u32;
                report.cancel_failures.extend(done.cancel_failures.into_iter().map(|f| format!("strategy {code}: {f}")));
                report.halted_strategies.push(code);
            }
            Err(e) => report.cancel_failures.push(format!("halt strategy {code}: {}", e.message)),
        }
    }
}

/// Send the closing orders of one portfolio. A strategy portfolio is traded
/// by its strategy only, so the strategy sends them. Failures go in the report.
async fn flatten_portfolio(state: &AppState, who: &AuthContext, portfolio_id: Uuid, report: &mut KillReport) {
    let strategy = state.strategies().by_portfolio_id(portfolio_id);
    let strategy_auth = strategy.as_ref().map(session::auth);
    let plan = FlattenPlan {
        who: strategy_auth.as_ref().unwrap_or(who),
        portfolio_id,
        band: strategy.as_ref().and_then(|s| s.price_band_pct).or(Some(FLATTEN_BAND_PCT)),
        md_owner: format!("kill:{portfolio_id}"),
        client_order_id: format!("flatten-kill-{}", &portfolio_id.simple().to_string()[..12]),
        kill: true,
    };
    match control::flatten_positions(state, &plan).await {
        Ok((sent, skipped)) => {
            report.flatten_sent += sent as u32;
            report.flatten_failures.extend(skipped.into_iter().map(|s| format!("{portfolio_id}: {s}")));
        }
        Err(e) => report.flatten_failures.push(format!("{portfolio_id}: {}", e.message)),
    }
}

/// Lift a halt. 403 when the actor's scope is narrower than the one that set it.
pub async fn resume(state: &AppState, actor: &Actor, target: ResumeTarget) -> Result<(), ApiError> {
    match target {
        ResumeTarget::Portfolio(id) => resume_portfolio(state, actor, id).await,
        ResumeTarget::Principal(id) => resume_principal(state, actor, id).await,
        ResumeTarget::All => {
            if !actor.is_admin {
                return Err(forbidden());
            }
            let fail = |e| internal("failed to resume", e);
            let portfolios: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM portfolio WHERE trading_state <> 'ACTIVE'")
                .fetch_all(state.pool())
                .await
                .map_err(fail)?;
            for id in portfolios {
                resume_portfolio(state, actor, id).await?;
            }
            let people: Vec<Uuid> =
                sqlx::query_scalar("SELECT principal_id FROM principal_halt").fetch_all(state.pool()).await.map_err(fail)?;
            for id in people {
                resume_principal(state, actor, id).await?;
            }
            Ok(())
        }
    }
}

fn scope_label(actor: &Actor, manages: bool) -> &'static str {
    if actor.is_admin {
        "admin"
    } else if manages {
        "pm"
    } else {
        "trader"
    }
}

async fn resume_portfolio(state: &AppState, actor: &Actor, portfolio_id: Uuid) -> Result<(), ApiError> {
    let fail = |e| internal("failed to resume", e);
    // Read before the lock: the price load is slow. A limit that trips
    // between this read and the lock trips the watcher again, which is right.
    let breached = risk_watch::breached_now(state, portfolio_id).await.map_err(fail)?;
    let mut tx = state.pool().begin().await.map_err(fail)?;
    resume_in(&mut tx, actor, portfolio_id, breached).await?;
    tx.commit().await.map_err(fail)
}

/// Lift a portfolio's state inside the caller's transaction. `breached`: the
/// loss limit is still over, so it is waived for today.
pub(crate) async fn resume_in(tx: &mut sqlx::PgConnection, actor: &Actor, portfolio_id: Uuid, breached: bool) -> Result<(), ApiError> {
    let fail = |e| internal("failed to resume", e);
    let row = sqlx::query("SELECT trading_state, state_scope FROM portfolio WHERE id = $1 FOR UPDATE")
        .bind(portfolio_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?
        .ok_or(ApiError { status: StatusCode::NOT_FOUND, message: "portfolio not found".into() })?;
    let current = portfolio_risk::parse_state(&row.get::<String, _>("trading_state")).map_err(fail)?;
    if current == TradingState::Active {
        return Ok(());
    }
    let scope: Option<String> = row.get("state_scope");
    let manages: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM portfolio_access WHERE principal_id = $1 AND portfolio_id = $2 AND role_code = 'pm')",
    )
    .bind(actor.principal_id)
    .bind(portfolio_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(fail)?;
    if !can_resume(actor, manages, scope.as_deref()) {
        return Err(forbidden());
    }
    portfolio_risk::set_state(&mut *tx, portfolio_id, TradingState::Active, None).await.map_err(fail)?;
    // With the loss still over the limit, the watcher would halt again at once.
    if breached {
        portfolio_risk::waive_loss_today(&mut *tx, portfolio_id, Utc::now().date_naive()).await.map_err(fail)?;
    }
    sqlx::query(
        "INSERT INTO risk_event (actor_principal_id, action, scope, portfolio_id, detail) VALUES ($1, 'resume', $2, $3, $4)",
    )
    .bind(actor.principal_id)
    .bind(scope_label(actor, manages))
    .bind(portfolio_id)
    .bind(format!("was {} ({}){}", portfolio_risk::state_str(current), scope.as_deref().unwrap_or("-"), if breached { ", loss waived today" } else { "" }))
    .execute(&mut *tx)
    .await
    .map_err(fail)?;
    Ok(())
}

async fn resume_principal(state: &AppState, actor: &Actor, target: Uuid) -> Result<(), ApiError> {
    let fail = |e| internal("failed to resume", e);
    // A person lifts their own halt. A pm lifts it for someone who shares a portfolio they manage.
    let manages: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM portfolio_access a JOIN portfolio_access t ON t.portfolio_id = a.portfolio_id \
         WHERE a.principal_id = $1 AND a.role_code = 'pm' AND t.principal_id = $2)",
    )
    .bind(actor.principal_id)
    .bind(target)
    .fetch_one(state.pool())
    .await
    .map_err(fail)?;
    if target != actor.principal_id && !can_resume(actor, manages, Some("manual")) {
        return Err(forbidden());
    }
    let mut tx = state.pool().begin().await.map_err(fail)?;
    let gone = sqlx::query("DELETE FROM principal_halt WHERE principal_id = $1").bind(target).execute(&mut *tx).await.map_err(fail)?;
    if gone.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO risk_event (actor_principal_id, action, scope, target_principal_id) VALUES ($1, 'resume', $2, $3)",
    )
    .bind(actor.principal_id)
    .bind(if target == actor.principal_id { "trader" } else { scope_label(actor, manages) })
    .bind(target)
    .execute(&mut *tx)
    .await
    .map_err(fail)?;
    tx.commit().await.map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz_schema_tests::migrated_db;
    use crate::strategies::test_support as t;
    use sqlx::PgPool;

    fn actor(is_admin: bool) -> Actor {
        Actor { principal_id: Uuid::new_v4(), is_admin }
    }

    #[test]
    fn can_resume_follows_scope_width() {
        let admin = actor(true);
        let pm = actor(false);
        for scope in [Some("admin"), Some("pm"), Some("limit"), Some("manual"), None] {
            assert!(can_resume(&admin, false, scope));
        }
        for scope in ["pm", "limit", "manual"] {
            assert!(can_resume(&pm, true, Some(scope)));
            assert!(!can_resume(&pm, false, Some(scope)), "a pm must manage the portfolio");
        }
        assert!(!can_resume(&pm, true, Some("admin")));
        assert!(!can_resume(&pm, true, None));
    }

    struct World {
        pool: PgPool,
        state: AppState,
    }

    async fn world() -> World {
        let pool = migrated_db().await;
        let state = t::state(pool.clone());
        World { pool, state }
    }

    /// A person with a role, who may trade the portfolio (when given).
    async fn person(w: &World, role: &str, portfolio: Option<Uuid>) -> Actor {
        // "admin" is a flag, not a role: it has no role row.
        let id = t::user(&w.pool, if role == "admin" { "viewer" } else { role }, "ACTIVE").await;
        if let Some(pf) = portfolio {
            t::grant(&w.pool, id, pf, true).await;
        }
        Actor { principal_id: id, is_admin: role == "admin" }
    }

    /// An order of `principal` in `portfolio` that works at no venue.
    async fn order(w: &World, portfolio: Uuid, principal: Uuid, origin: &str) -> Uuid {
        let account = t::seed_account(&w.pool, portfolio).await;
        let connection: String =
            sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&w.pool).await.unwrap();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, origin) \
             VALUES ($1, 'test', $2, $3, $4, $5, '1', 'buy', 'limit', 'gtc', 1, 1, 1, 0, 'submitted', 0, $6)",
        )
        .bind(id)
        .bind(principal)
        .bind(portfolio)
        .bind(account)
        .bind(connection)
        .bind(origin)
        .execute(&w.pool)
        .await
        .unwrap();
        id
    }

    async fn status(w: &World, order: Uuid) -> String {
        t::order_status(&w.pool, order).await
    }

    async fn pf_state(w: &World, pf: Uuid) -> (String, Option<String>) {
        sqlx::query_as("SELECT trading_state, state_scope FROM portfolio WHERE id = $1").bind(pf).fetch_one(&w.pool).await.unwrap()
    }

    async fn events(w: &World, action: &str) -> Vec<(Option<Uuid>, String)> {
        sqlx::query_as("SELECT actor_principal_id, scope FROM risk_event WHERE action = $1").bind(action).fetch_all(&w.pool).await.unwrap()
    }

    /// A partly filled block in `staging` with a plan over `kids`; the fill (4 at 100) sits on staging.
    async fn block(w: &World, staging: Uuid, kids: &[Uuid]) -> Uuid {
        let trader = person(w, "trader", None).await;
        let id = order(w, staging, trader.principal_id, "API").await;
        sqlx::query("UPDATE order_state SET status = 'partially_filled', cum_qty = 4, avg_px = 100 WHERE order_id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE instrument SET lot_size = 1 WHERE id::text = '1'").execute(&w.pool).await.unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, '1', 4, 100, 0)")
            .bind(staging)
            .execute(&w.pool)
            .await
            .unwrap();
        let legs: Vec<_> = kids
            .iter()
            .enumerate()
            .map(|(i, p)| crate::allocations::split::Leg { portfolio_id: *p, weight: 1.0, residual: i == 0 })
            .collect();
        let mut tx = w.pool.begin().await.unwrap();
        crate::allocations::plan::save_plan(&mut tx, id, crate::allocations::split::Mode::Weight, &legs, Uuid::new_v4()).await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    async fn net(w: &World, pf: Uuid) -> f64 {
        sqlx::query_scalar("SELECT net_qty::float8 FROM position WHERE portfolio_id = $1 AND instrument_id = '1'")
            .bind(pf)
            .fetch_optional(&w.pool)
            .await
            .unwrap()
            .unwrap_or(0.0)
    }

    async fn pm_of(w: &World, pf: Uuid) -> Actor {
        person(w, "pm", Some(pf)).await
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn killing_a_child_cancels_the_block_and_allocates_the_part() {
        let w = world().await;
        let (staging, a, b) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let blk = block(&w, staging, &[a, b]).await;
        let pm = pm_of(&w, a).await;
        let report = kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        assert_eq!(status(&w, blk).await, "canceled");
        assert_eq!(report.cancelled, 1);
        assert_eq!(pf_state(&w, staging).await, ("ACTIVE".into(), None));
        crate::allocations::finalize::finalize(&w.pool, &crate::event_bus::EventBus::new(), blk).await.unwrap();
        assert_eq!((net(&w, a).await, net(&w, b).await), (2.0, 2.0));
        // A second kill finds nothing to cancel.
        let again = kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        assert_eq!((again.cancelled, again.cancel_failures.len()), (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn killing_a_child_of_a_routed_block_asks_the_venue_then_allocates_the_part() {
        let w = world().await;
        let (staging, a, b) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let blk = block(&w, staging, &[a, b]).await;
        sqlx::query("UPDATE order_state SET external_order_id = 'v-block' WHERE order_id = $1").bind(blk).execute(&w.pool).await.unwrap();
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM order_state WHERE order_id = $1")
            .bind(blk)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register(&conn, "PAPER", std::sync::Arc::new(Venue));
        w.state.swap_registry(registry);
        let pm = pm_of(&w, a).await;
        kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        // The venue's report closes the order. Until then nothing is allocated.
        assert_eq!(status(&w, blk).await, "partially_filled");
        let bus = crate::event_bus::EventBus::new();
        crate::allocations::finalize::finalize(&w.pool, &bus, blk).await.unwrap();
        assert_eq!(net(&w, a).await, 0.0);
        sqlx::query("UPDATE order_state SET status = 'canceled' WHERE order_id = $1").bind(blk).execute(&w.pool).await.unwrap();
        crate::allocations::finalize::finalize(&w.pool, &bus, blk).await.unwrap();
        assert_eq!((net(&w, a).await, net(&w, b).await), (2.0, 2.0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_child_flattened_before_the_allocation_still_gets_its_share() {
        let w = world().await;
        let (staging, a, b) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let blk = block(&w, staging, &[a, b]).await;
        let pm = pm_of(&w, a).await;
        kill(&w.state, &pm, KillScope::Managed, true).await.unwrap();
        assert_eq!(status(&w, blk).await, "canceled");
        crate::allocations::finalize::finalize(&w.pool, &crate::event_bus::EventBus::new(), blk).await.unwrap();
        assert_eq!((net(&w, a).await, net(&w, b).await), (2.0, 2.0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn killing_the_staging_portfolio_cancels_its_block() {
        let w = world().await;
        let (staging, a) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let blk = block(&w, staging, &[a]).await;
        let pm = pm_of(&w, staging).await;
        let report = kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        assert_eq!((status(&w, blk).await, report.cancelled), ("canceled".into(), 1));
        assert_eq!(pf_state(&w, a).await, ("ACTIVE".into(), None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_does_not_touch_a_block_that_names_other_portfolios() {
        let w = world().await;
        let (staging, a, other) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let blk = block(&w, staging, &[a]).await;
        let pm = pm_of(&w, other).await;
        let report = kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        assert_eq!((status(&w, blk).await, report.cancelled), ("partially_filled".into(), 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_all_cancels_a_block_once() {
        let w = world().await;
        let (staging, a) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let blk = block(&w, staging, &[a]).await;
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE status IN ('submitted', 'routed', 'partially_filled')")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        let admin = person(&w, "admin", None).await;
        let report = kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        assert_eq!(status(&w, blk).await, "canceled");
        assert_eq!(report.cancelled as i64, before);
        assert!(report.cancel_failures.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_all_halts_every_portfolio_and_cancels_every_open_order() {
        let w = world().await;
        let (a, b) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let trader = person(&w, "trader", None).await;
        let (oa, ob) = (order(&w, a, trader.principal_id, "API").await, order(&w, b, trader.principal_id, "API").await);
        let admin = person(&w, "admin", None).await;
        let report = kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        assert_eq!((status(&w, oa).await, status(&w, ob).await), ("canceled".into(), "canceled".into()));
        assert_eq!(pf_state(&w, a).await, ("HALTED".into(), Some("admin".into())));
        assert_eq!(pf_state(&w, b).await, ("HALTED".into(), Some("admin".into())));
        assert!(report.halted_portfolios.contains(&a) && report.halted_portfolios.contains(&b));
        assert_eq!(report.cancelled, 2);
        // Not an admin: refused.
        assert_eq!(kill(&w.state, &trader, KillScope::All, false).await.unwrap_err().status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_cancels_armed_stops() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let trader = person(&w, "trader", None).await;
        let stop = order(&w, pf, trader.principal_id, "API").await;
        sqlx::query("UPDATE order_state SET status = 'armed', synthetic = true, armed_at = now() WHERE order_id = $1")
            .bind(stop)
            .execute(&w.pool)
            .await
            .unwrap();
        let admin = person(&w, "admin", None).await;
        let report = kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        assert_eq!((status(&w, stop).await.as_str(), report.cancelled), ("canceled", 1));
        assert!(report.cancel_failures.is_empty(), "{:?}", report.cancel_failures);
        let reason: String = sqlx::query_scalar("SELECT payload_json::text FROM order_event WHERE order_id = $1 AND event_type = 'order_canceled'")
            .bind(stop)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert!(reason.contains("kill switch"), "{reason}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_cancels_pending_orders() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let trader = person(&w, "trader", None).await;
        let held = order(&w, pf, trader.principal_id, "API").await;
        sqlx::query("UPDATE order_state SET status = 'pending_approval', external_order_id = NULL WHERE order_id = $1")
            .bind(held)
            .execute(&w.pool)
            .await
            .unwrap();
        let admin = person(&w, "admin", None).await;
        let report = kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        assert_eq!((status(&w, held).await.as_str(), report.cancelled), ("canceled", 1));
        assert!(report.cancel_failures.is_empty(), "{:?}", report.cancel_failures);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_managed_touches_only_managed_portfolios() {
        let w = world().await;
        let (mine, other) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let pm = person(&w, "pm", Some(mine)).await;
        let trader = person(&w, "trader", None).await;
        let (o1, o2) = (order(&w, mine, trader.principal_id, "API").await, order(&w, other, trader.principal_id, "API").await);
        let report = kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        assert_eq!(report.halted_portfolios, vec![mine]);
        assert_eq!(pf_state(&w, mine).await, ("HALTED".into(), Some("pm".into())));
        assert_eq!(pf_state(&w, other).await, ("ACTIVE".into(), None));
        assert_eq!((status(&w, o1).await, status(&w, o2).await), ("canceled".into(), "submitted".into()));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_own_cancels_only_own_orders_and_halts_the_person() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let (me, other) = (person(&w, "trader", Some(pf)).await, person(&w, "trader", Some(pf)).await);
        let (mine, theirs) = (order(&w, pf, me.principal_id, "API").await, order(&w, pf, other.principal_id, "API").await);
        let report = kill(&w.state, &me, KillScope::Own, false).await.unwrap();
        assert_eq!((status(&w, mine).await, status(&w, theirs).await), ("canceled".into(), "submitted".into()));
        assert_eq!(report.halted_principal, Some(me.principal_id));
        assert!(report.halted_portfolios.is_empty());
        let mut conn = w.pool.acquire().await.unwrap();
        assert!(portfolio_risk::principal_halted(&mut conn, me.principal_id).await.unwrap());
        assert!(!portfolio_risk::principal_halted(&mut conn, other.principal_id).await.unwrap());
        assert_eq!(pf_state(&w, pf).await, ("ACTIVE".into(), None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_own_halts_the_owned_strategies_and_cancels_their_orders() {
        let w = world().await;
        let (mine, other) = (t::seed_strategy(&w.pool).await, t::seed_strategy(&w.pool).await);
        w.state.strategies().reload(&w.pool).await.unwrap();
        let (owner, pf, service): (Uuid, Uuid, Uuid) =
            sqlx::query_as("SELECT owner_principal_id, portfolio_id, principal_id FROM strategy WHERE code = $1")
                .bind(&mine)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        let (other_pf, other_service): (Uuid, Uuid) =
            sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1").bind(&other).fetch_one(&w.pool).await.unwrap();
        let (o1, o2) = (order(&w, pf, service, "FIX").await, order(&w, other_pf, other_service, "FIX").await);
        let me = Actor { principal_id: owner, is_admin: false };
        let report = kill(&w.state, &me, KillScope::Own, false).await.unwrap();
        assert_eq!(report.halted_strategies, vec![mine.clone()]);
        assert_eq!((status(&w, o1).await, status(&w, o2).await), ("canceled".into(), "submitted".into()));
        let states: Vec<(String, String, bool)> =
            sqlx::query_as("SELECT code, state, rest_enabled FROM strategy WHERE code = ANY($1) ORDER BY code = $2 DESC")
                .bind(vec![mine.clone(), other.clone()])
                .bind(&mine)
                .fetch_all(&w.pool)
                .await
                .unwrap();
        assert_eq!(states, vec![(mine, "HALTED".into(), true), (other, "ACTIVE".into(), true)]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn own_scope_refuses_flatten() {
        let w = world().await;
        let me = person(&w, "trader", None).await;
        let e = kill(&w.state, &me, KillScope::Own, true).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::BAD_REQUEST, "flatten_needs_portfolio_scope"));
        let mut conn = w.pool.acquire().await.unwrap();
        assert!(!portfolio_risk::principal_halted(&mut conn, me.principal_id).await.unwrap(), "nothing changed");
    }

    /// A strategy portfolio with a position of 5, one working order, one fill
    /// (so an account has traded it) and a live mark.
    async fn strategy_world(w: &World) -> (String, Uuid, Uuid, i64) {
        let code = t::seed_strategy(&w.pool).await;
        let (pf, service): (Uuid, Uuid) =
            sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1").bind(&code).fetch_one(&w.pool).await.unwrap();
        let account = t::seed_account(&w.pool, pf).await;
        let conn: String =
            sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&w.pool).await.unwrap();
        // A Binance spot pair: a feed covers it, so a flatten order can be priced.
        sqlx::query("INSERT INTO venue (code, name) VALUES ('BINANCE', 'b') ON CONFLICT DO NOTHING").execute(&w.pool).await.unwrap();
        sqlx::query("INSERT INTO currency (code, name) VALUES ('USDT', 'tether') ON CONFLICT DO NOTHING").execute(&w.pool).await.unwrap();
        let inst: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'BINANCE', 'k', 'CRYPTO', 'SPOT', 'USDT', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(format!("KF{}USDT", &Uuid::new_v4().simple().to_string()[..8].to_uppercase()))
        .fetch_one(&w.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'KSYM', true)")
            .bind(inst)
            .bind(&conn)
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO strategy_connection (strategy_code, broker_code, account_id) VALUES ($1, $2, $3)")
            .bind(&code)
            .bind(&conn)
            .bind(account)
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 5, 1, 0)")
            .bind(pf)
            .bind(inst.to_string())
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, origin) \
             VALUES ($1, 'fill', $2, $3, $4, $5, $6, 'buy', 'limit', 'gtc', 1, 5, 0, 5, 'filled', 0, 'API')",
        )
        .bind(Uuid::new_v4())
        .bind(service)
        .bind(pf)
        .bind(account)
        .bind(&conn)
        .bind(inst.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
        crate::order_entry::tests::grant_venues(&w.pool, pf, &[conn.as_str()]).await;
        w.state.strategies().reload(&w.pool).await.unwrap();
        w.state.marks().set(inst, 0.9, 1.1, None, "TEST", false);
        (code, pf, service, inst)
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_with_flatten_cancels_first_and_keeps_flatten_orders() {
        let w = world().await;
        let (_code, pf, service, _inst) = strategy_world(&w).await;
        let old = order(&w, pf, service, "API").await;
        let pm = person(&w, "pm", Some(pf)).await;
        let report = kill(&w.state, &pm, KillScope::Managed, true).await.unwrap();
        assert_eq!(status(&w, old).await, "canceled");
        assert_eq!(pf_state(&w, pf).await, ("HALTED".into(), Some("pm".into())));
        // The order got past the gate (the state was Reducing). It failed at
        // routing: this test has no venue adapter.
        assert_eq!(report.flatten_sent, 0);
        assert!(report.flatten_failures.iter().any(|f| f.contains("no adapter")), "{:?}", report.flatten_failures);
    }

    struct Venue;

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for Venue {
        async fn submit_order(&self, _: &gateway::adapter::BrokerOrderRequest) -> Result<gateway::adapter::BrokerOrderResponse, gateway::adapter::BrokerError> {
            Ok(gateway::adapter::BrokerOrderResponse { external_order_id: "v-1".into() })
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), gateway::adapter::BrokerError> {
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_flatten_order_is_sent_through_the_gate() {
        let w = world().await;
        let (_code, pf, service, _inst) = strategy_world(&w).await;
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE portfolio_id = $1 LIMIT 1")
            .bind(pf)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register(&conn, "PAPER", std::sync::Arc::new(Venue));
        w.state.swap_registry(registry);
        let _ = service;
        let pm = person(&w, "pm", Some(pf)).await;
        let report = kill(&w.state, &pm, KillScope::Managed, true).await.unwrap();
        assert_eq!(report.flatten_sent, 1, "{:?}", report.flatten_failures);
        assert_eq!(pf_state(&w, pf).await, ("HALTED".into(), Some("pm".into())));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn flatten_on_a_halted_book_goes_reducing_then_halted_again() {
        let w = world().await;
        let (_code, pf, _service, _inst) = strategy_world(&w).await;
        let pm = person(&w, "pm", Some(pf)).await;
        kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        assert_eq!(pf_state(&w, pf).await.0, "HALTED");
        let report = kill(&w.state, &pm, KillScope::Managed, true).await.unwrap();
        // The flatten order reached the gate, which only Reducing opens.
        assert!(report.flatten_failures.iter().all(|f| !f.contains("trading_halted")), "{:?}", report.flatten_failures);
        assert_eq!(pf_state(&w, pf).await, ("HALTED".into(), Some("pm".into())));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn flatten_of_an_admin_halt_by_a_pm_is_refused_and_changes_nothing() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let pm = person(&w, "pm", Some(pf)).await;
        let admin = person(&w, "admin", None).await;
        kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        let e = kill(&w.state, &pm, KillScope::Managed, true).await.unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        assert_eq!(pf_state(&w, pf).await, ("HALTED".into(), Some("admin".into())));
        assert_eq!(events(&w, "kill").await.len(), 1, "no event for the refused kill");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn managed_kill_without_a_managed_portfolio_is_not_found() {
        let w = world().await;
        let pm = person(&w, "pm", None).await;
        assert_eq!(kill(&w.state, &pm, KillScope::Managed, false).await.unwrap_err().status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_leaves_strategy_sessions_and_state_alone() {
        let w = world().await;
        let (code, pf, service, _) = strategy_world(&w).await;
        order(&w, pf, service, "API").await;
        let admin = person(&w, "admin", None).await;
        let before: (String, bool) =
            sqlx::query_as("SELECT state, rest_enabled FROM strategy WHERE code = $1").bind(&code).fetch_one(&w.pool).await.unwrap();
        kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        let after: (String, bool) =
            sqlx::query_as("SELECT state, rest_enabled FROM strategy WHERE code = $1").bind(&code).fetch_one(&w.pool).await.unwrap();
        assert_eq!(before, after);
        let cached = w.state.strategies().by_code(&code).unwrap();
        assert_eq!((portfolio_risk::state_str(cached.state), cached.rest_enabled), (before.0.as_str(), before.1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_writes_one_risk_event_with_the_actor() {
        let w = world().await;
        let (a, b) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let trader = person(&w, "trader", None).await;
        order(&w, a, trader.principal_id, "API").await;
        order(&w, b, trader.principal_id, "API").await;
        let admin = person(&w, "admin", None).await;
        kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        assert_eq!(events(&w, "kill").await, vec![(Some(admin.principal_id), "admin".to_string())]);
        let cancelled: i32 = sqlx::query_scalar("SELECT cancelled FROM risk_event WHERE action = 'kill'").fetch_one(&w.pool).await.unwrap();
        assert_eq!(cancelled, 2);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn resume_writes_a_risk_event() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let pm = person(&w, "pm", Some(pf)).await;
        kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        resume(&w.state, &pm, ResumeTarget::Portfolio(pf)).await.unwrap();
        assert_eq!(pf_state(&w, pf).await, ("ACTIVE".into(), None));
        assert_eq!(events(&w, "resume").await, vec![(Some(pm.principal_id), "pm".to_string())]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn resume_needs_the_scope_of_the_kill() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let pm = person(&w, "pm", Some(pf)).await;
        let admin = person(&w, "admin", None).await;
        kill(&w.state, &admin, KillScope::All, false).await.unwrap();
        let e = resume(&w.state, &pm, ResumeTarget::Portfolio(pf)).await.unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        assert_eq!(pf_state(&w, pf).await.0, "HALTED");
        resume(&w.state, &admin, ResumeTarget::All).await.unwrap();
        assert_eq!(pf_state(&w, pf).await, ("ACTIVE".into(), None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_person_resumes_their_own_halt_and_no_other() {
        let w = world().await;
        let (me, other) = (person(&w, "trader", None).await, person(&w, "trader", None).await);
        kill(&w.state, &me, KillScope::Own, false).await.unwrap();
        assert_eq!(resume(&w.state, &other, ResumeTarget::Principal(me.principal_id)).await.unwrap_err().status, StatusCode::FORBIDDEN);
        resume(&w.state, &me, ResumeTarget::Principal(me.principal_id)).await.unwrap();
        assert_eq!(events(&w, "resume").await, vec![(Some(me.principal_id), "trader".to_string())]);
        let mut conn = w.pool.acquire().await.unwrap();
        assert!(!portfolio_risk::principal_halted(&mut conn, me.principal_id).await.unwrap());
    }

    /// A manual kill, then a resume while the loss is still over the limit:
    /// the watcher must not halt again at once.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn resume_waives_a_loss_that_is_still_breached() {
        let w = world().await;
        w.state.calendars().set_for_test(Default::default());
        let pf = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status, base_currency) VALUES ($1, $2, $2, 'ACTIVE', 'USD')")
            .bind(pf)
            .bind(format!("rk-{}", pf.simple()))
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_daily_loss) VALUES ($1, 50)").bind(pf).execute(&w.pool).await.unwrap();
        sqlx::query("INSERT INTO currency (code, name) VALUES ('USD', 'US dollar') ON CONFLICT DO NOTHING").execute(&w.pool).await.unwrap();
        let venue: String = sqlx::query_scalar("SELECT code FROM venue ORDER BY code LIMIT 1").fetch_one(&w.pool).await.unwrap();
        let inst: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ('RK1', $1, 'RK1', 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(venue)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost) VALUES ($1, $2, 10, 100)")
            .bind(pf)
            .bind(inst.to_string())
            .execute(&w.pool)
            .await
            .unwrap();
        let prev = crate::pricing::previous_session(None, Utc::now()).expect("previous session");
        sqlx::query("INSERT INTO daily_close (instrument_id, session_date, price, kind, source) VALUES ($1, $2, 100, 'official_close', 'TEST')")
            .bind(inst)
            .bind(prev)
            .execute(&w.pool)
            .await
            .unwrap();
        w.state.marks().set(inst, 89.99, 90.01, None, "TEST", false); // 10 x -10 = -100
        let pm = person(&w, "pm", Some(pf)).await;
        kill(&w.state, &pm, KillScope::Managed, false).await.unwrap();
        resume(&w.state, &pm, ResumeTarget::Portfolio(pf)).await.unwrap();
        let today = Utc::now().date_naive();
        assert_eq!(risk_watch::check_portfolio(&w.state, pf, today).await.unwrap(), None);
        assert_eq!(pf_state(&w, pf).await, ("ACTIVE".into(), None));
    }
}
