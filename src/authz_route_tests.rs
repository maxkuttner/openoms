//! Role enforcement on the trading routes (orders, positions, submit, cancel).
//! DB tests: run with `--ignored` against a migrated database (see
//! `handlers::tests::test_pool`). Rows are left behind (order_event is
//! append-only), so every seeded code carries a fresh UUID.

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{AuthContext, AuthMethod};
use crate::domain::orders::state::{OrderSide, OrderType, TimeInForce};
use crate::handlers::tests::{seed_instrument, seed_order_state, test_app_state, test_pool};
use crate::handlers::{self, BlotterFilter, SubmitOrderRequest};

/// An ACTIVE principal of `kind` holding `role`.
async fn user(pool: &PgPool, role: &str, kind: &str) -> AuthContext {
    let id = Uuid::new_v4();
    let code = format!("authz-route-{role}-{id}");
    sqlx::query(
        "INSERT INTO principal (id, code, principal_type, display_name, status) \
         VALUES ($1, $2, $3, $2, 'ACTIVE')",
    )
    .bind(id)
    .bind(&code)
    .bind(kind)
    .execute(pool)
    .await
    .expect("seed principal");
    sqlx::query("INSERT INTO principal_role (principal_id, role_code) VALUES ($1, $2)")
        .bind(id)
        .bind(role)
        .execute(pool)
        .await
        .expect("seed role");
    // A human who signed in and passed MFA; the MFA tests below take it away.
    AuthContext { principal_id: id, principal_code: code, auth_method: AuthMethod::Oidc, mfa: true }
}

async fn grant(pool: &PgPool, principal_id: Uuid, portfolio_id: Uuid, can_trade: bool) {
    sqlx::query(
        "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_trade, can_view) \
         VALUES ($1, $2, $3, $4, true)",
    )
    .bind(Uuid::new_v4())
    .bind(principal_id)
    .bind(portfolio_id)
    .bind(can_trade)
    .execute(pool)
    .await
    .expect("seed grant");
}

/// An order by `owner` in a fresh portfolio; returns (order, portfolio).
async fn order(pool: &PgPool, owner: Uuid) -> (Uuid, Uuid) {
    let instrument = seed_instrument(pool, "AUTHZ").await;
    let order_id = seed_order_state(pool, owner, instrument, "authz-route").await;
    (order_id, portfolio_of(pool, order_id).await)
}

async fn order_in(pool: &PgPool, owner: Uuid, portfolio: Uuid) -> Uuid {
    let (order_id, _) = order(pool, owner).await;
    sqlx::query("UPDATE order_state SET portfolio_id = $2 WHERE order_id = $1")
        .bind(order_id)
        .bind(portfolio)
        .execute(pool)
        .await
        .expect("move order");
    order_id
}

async fn portfolio_of(pool: &PgPool, order_id: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT portfolio_id FROM order_state WHERE order_id = $1")
        .bind(order_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A portfolio granted one venue that routes to a broker no adapter serves, and
/// an instrument tradeable there: a permitted submit stores the order and then
/// fails routing with 503.
pub(crate) async fn tradeable_portfolio(pool: &PgPool) -> (Uuid, i64) {
    let s = Uuid::new_v4().simple().to_string();
    let instrument = seed_instrument(pool, "AUTHZSUB").await;
    let broker = format!("AUTHZ{s}");
    sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $1, 'PAPER', 'ACTIVE')")
        .bind(&broker)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, $3, true)")
        .bind(instrument)
        .bind(&broker)
        .bind(format!("SYM{s}"))
        .execute(pool)
        .await
        .unwrap();
    let portfolio = Uuid::new_v4();
    sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
        .bind(portfolio)
        .bind(format!("authz-{s}"))
        .execute(pool)
        .await
        .unwrap();
    crate::order_entry::tests::grant_venues(pool, portfolio, &[&broker]).await;
    (portfolio, instrument)
}

fn submit_request(portfolio: Uuid, instrument: i64) -> (Uuid, SubmitOrderRequest) {
    let order_id = Uuid::new_v4();
    let req = SubmitOrderRequest {
        order_id: order_id.to_string(),
        client_order_id: format!("authz-{order_id}"),
        portfolio_id: portfolio.to_string(),
        account_id: None,
        instrument_id: Some(instrument.to_string()),
        symbol: None,
        venue: None,
        side: OrderSide::Buy,
        order_type: OrderType::Market,
        time_in_force: TimeInForce::Day,
        limit_price: None,
        stop_price: None,
        trail_amount: None,
        trail_percent: None,
        quantity: 1.0,
        contingency: None,
        allocation: None,
        algo: None,
        reduce_only: false,
        post_only: false,
    };
    (order_id, req)
}

fn no_filter() -> BlotterFilter {
    BlotterFilter {
        status: None,
        portfolio_id: None,
        instrument_id: None,
        principal_id: None,
        broker_connection_code: None,
        side: None,
        since: None,
        until: None,
        limit: Some(500),
        offset: None,
        client_order_id: None,
    }
}

/// Whether `auth` may cancel `order_id`. The order is made terminal first, so
/// an authorized cancel stops at 422 ("already terminal") without touching the
/// event stream; a refused one is 403 before the order is read.
async fn may_cancel(pool: &PgPool, auth: &AuthContext, order_id: Uuid) -> Result<bool, StatusCode> {
    sqlx::query("UPDATE order_state SET status = 'filled' WHERE order_id = $1")
        .bind(order_id)
        .execute(pool)
        .await
        .unwrap();
    let state = test_app_state(pool.clone());
    match crate::order_entry::cancel(&state, auth, order_id, None).await {
        Err(e) if e.status == StatusCode::UNPROCESSABLE_ENTITY => Ok(true),
        Err(e) if e.status == StatusCode::FORBIDDEN => Ok(false),
        Err(e) => Err(e.status),
        Ok(_) => panic!("a terminal order cannot be cancelled"),
    }
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn trader_cannot_cancel_other_traders_order() {
    let pool = test_pool().await;
    let alice = user(&pool, "trader", "HUMAN").await;
    let bob = user(&pool, "trader", "HUMAN").await;
    let (order_id, portfolio) = order(&pool, alice.principal_id).await;
    grant(&pool, alice.principal_id, portfolio, true).await;
    grant(&pool, bob.principal_id, portfolio, true).await;

    assert_eq!(may_cancel(&pool, &bob, order_id).await, Ok(false));
    assert_eq!(
        may_cancel(&pool, &alice, order_id).await,
        Ok(true),
        "own order cancels"
    );
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn pm_can_cancel_any_order_in_portfolio() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let pm = user(&pool, "pm", "HUMAN").await;
    let (order_id, portfolio) = order(&pool, trader.principal_id).await;
    grant(&pool, pm.principal_id, portfolio, true).await;
    // cancel_any is not a default grant: an admin grants it.
    crate::access_grants::grant_via_group(&pool, pm.principal_id, &[crate::access_grants::GrantKey::CancelAny]).await;

    assert_eq!(may_cancel(&pool, &pm, order_id).await, Ok(true));
}

async fn listed(pool: &PgPool, auth: &AuthContext) -> Vec<Uuid> {
    let state = test_app_state(pool.clone());
    let Json(rows) =
        handlers::list_orders(State(state), Extension(auth.clone()), Query(no_filter()))
            .await
            .expect("list orders");
    rows.into_iter().map(|r| r.order_id).collect()
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn trader_list_orders_shows_only_own() {
    let pool = test_pool().await;
    let me = user(&pool, "trader", "HUMAN").await;
    let other = user(&pool, "trader", "HUMAN").await;
    let (mine, portfolio) = order(&pool, me.principal_id).await;
    let theirs = order_in(&pool, other.principal_id, portfolio).await;
    grant(&pool, me.principal_id, portfolio, true).await;

    let seen = listed(&pool, &me).await;
    assert!(seen.contains(&mine));
    assert!(
        !seen.contains(&theirs),
        "another trader's order must not be listed"
    );
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn blotter_flags_block_orders() {
    let pool = test_pool().await;
    let me = user(&pool, "trader", "HUMAN").await;
    let (block, portfolio) = order(&pool, me.principal_id).await;
    let plain = order_in(&pool, me.principal_id, portfolio).await;
    grant(&pool, me.principal_id, portfolio, true).await;
    sqlx::query("INSERT INTO allocation_plan (order_id, mode, created_by) VALUES ($1, 'weight', $2)")
        .bind(block)
        .bind(me.principal_id)
        .execute(&pool)
        .await
        .unwrap();

    let state = test_app_state(pool.clone());
    let Json(rows) = handlers::list_orders(State(state), Extension(me.clone()), Query(no_filter())).await.expect("list orders");
    let flag = |id: Uuid| rows.iter().find(|r| r.order_id == id).map(|r| r.is_block);
    assert_eq!(flag(block), Some(true));
    assert_eq!(flag(plain), Some(false));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn viewer_list_orders_shows_all_in_portfolio() {
    let pool = test_pool().await;
    let viewer = user(&pool, "viewer", "HUMAN").await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let (a, portfolio) = order(&pool, trader.principal_id).await;
    let b = order_in(&pool, trader.principal_id, portfolio).await;
    let (outside, _) = order(&pool, trader.principal_id).await;
    grant(&pool, viewer.principal_id, portfolio, false).await;

    let seen = listed(&pool, &viewer).await;
    assert!(seen.contains(&a) && seen.contains(&b));
    assert!(
        !seen.contains(&outside),
        "a portfolio without a grant stays hidden"
    );
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn idor_get_order_outside_scope_is_403() {
    let pool = test_pool().await;
    let me = user(&pool, "trader", "HUMAN").await;
    let other = user(&pool, "trader", "HUMAN").await;
    // Another portfolio entirely, and another trader's order in my own one.
    let (foreign, _) = order(&pool, other.principal_id).await;
    let (mine, portfolio) = order(&pool, me.principal_id).await;
    let neighbour = order_in(&pool, other.principal_id, portfolio).await;
    grant(&pool, me.principal_id, portfolio, true).await;

    let get = |id: Uuid| {
        let state = test_app_state(pool.clone());
        let auth = me.clone();
        async move {
            handlers::get_order(State(state), Extension(auth), Path(id.to_string()))
                .await
                .map(|_| ())
                .map_err(|e| e.status)
        }
    };
    assert_eq!(get(foreign).await, Err(StatusCode::FORBIDDEN));
    assert_eq!(get(neighbour).await, Err(StatusCode::FORBIDDEN));
    assert_eq!(get(mine).await, Ok(()));
    assert_eq!(get(Uuid::new_v4()).await, Err(StatusCode::NOT_FOUND));

    let events = crate::order_events::get_order_events(
        State(test_app_state(pool.clone())),
        Extension(me.clone()),
        Path(neighbour.to_string()),
    )
    .await;
    assert_eq!(events.err().map(|e| e.status), Some(StatusCode::FORBIDDEN));

    let allocs = crate::allocations::api::list_allocations(
        State(test_app_state(pool.clone())),
        Extension(me.clone()),
        Path(neighbour),
    )
    .await;
    assert_eq!(allocs.err().map(|e| e.status), Some(StatusCode::FORBIDDEN));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn idor_positions_outside_scope_is_403() {
    let pool = test_pool().await;
    let me = user(&pool, "trader", "HUMAN").await;
    let nobody = user(&pool, "trader", "HUMAN").await;
    let (_, portfolio) = order(&pool, nobody.principal_id).await;
    let (_, mine) = order(&pool, me.principal_id).await;
    grant(&pool, me.principal_id, mine, false).await;

    let positions = |p: Uuid| {
        let state = test_app_state(pool.clone());
        let auth = me.clone();
        async move {
            handlers::get_portfolio_positions(State(state), Extension(auth), Path(p))
                .await
                .map(|_| ())
                .map_err(|e| e.status)
        }
    };
    assert_eq!(positions(portfolio).await, Err(StatusCode::FORBIDDEN));
    assert_eq!(positions(mine).await, Ok(()));

    // A role without positions.view is refused even with a grant.
    let roleless = user(&pool, "viewer", "HUMAN").await;
    sqlx::query("DELETE FROM principal_role WHERE principal_id = $1")
        .bind(roleless.principal_id)
        .execute(&pool)
        .await
        .unwrap();
    grant(&pool, roleless.principal_id, mine, true).await;
    let r = handlers::get_portfolio_positions(
        State(test_app_state(pool.clone())),
        Extension(roleless),
        Path(mine),
    )
    .await;
    assert_eq!(r.err().map(|e| e.status), Some(StatusCode::FORBIDDEN));
}

pub(crate) async fn submit(
    pool: &PgPool,
    auth: &AuthContext,
    portfolio: Uuid,
    instrument: i64,
) -> (Uuid, StatusCode) {
    let (order_id, req) = submit_request(portfolio, instrument);
    let state = test_app_state(pool.clone());
    let status =
        match handlers::orders_submit(State(state), Extension(auth.clone()), Json(req)).await {
            Ok(r) => r.status(),
            Err(e) => e.status,
        };
    (order_id, status)
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn idor_submit_to_ungranted_portfolio_is_403() {
    let pool = test_pool().await;
    let (portfolio, instrument) = tradeable_portfolio(&pool).await;

    let stranger = user(&pool, "trader", "HUMAN").await;
    assert_eq!(
        submit(&pool, &stranger, portfolio, instrument).await.1,
        StatusCode::FORBIDDEN
    );

    // In scope, but the role cannot create orders.
    let viewer = user(&pool, "viewer", "HUMAN").await;
    grant(&pool, viewer.principal_id, portfolio, true).await;
    assert_eq!(
        submit(&pool, &viewer, portfolio, instrument).await.1,
        StatusCode::FORBIDDEN
    );

    // The role can, but the grant is view-only.
    let view_only = user(&pool, "trader", "HUMAN").await;
    grant(&pool, view_only.principal_id, portfolio, false).await;
    assert_eq!(
        submit(&pool, &view_only, portfolio, instrument).await.1,
        StatusCode::FORBIDDEN
    );
}

/// A strategy with `owner` as its responsible user; returns the strategy's principal.
async fn strategy_of(pool: &PgPool, owner: Uuid) -> AuthContext {
    let service = user(pool, "strategy", "STRATEGY").await;
    let portfolio = Uuid::new_v4();
    let code = format!("authz-st-{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
        .bind(portfolio)
        .bind(&code)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO strategy (code, name, portfolio_id, owner_principal_id, principal_id, sender_comp_id, target_comp_id) \
         VALUES ($1, $1, $2, $3, $4, $1, 'OMS')",
    )
    .bind(&code)
    .bind(portfolio)
    .bind(owner)
    .bind(service.principal_id)
    .execute(pool)
    .await
    .unwrap();
    AuthContext::machine(service.principal_id, service.principal_code)
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn strategy_api_key_can_still_submit_and_cancel() {
    let pool = test_pool().await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let strategy = strategy_of(&pool, owner.principal_id).await;
    let (portfolio, instrument) = tradeable_portfolio(&pool).await;
    grant(&pool, strategy.principal_id, portfolio, true).await;

    let (_, status) = submit(&pool, &strategy, portfolio, instrument).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "authorized; only routing fails"
    );

    // cancel_any: someone else's order in the strategy's granted portfolio.
    let human = user(&pool, "trader", "HUMAN").await;
    let order_id = order_in(&pool, human.principal_id, portfolio).await;
    assert_eq!(may_cancel(&pool, &strategy, order_id).await, Ok(true));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn submit_stamps_responsible_principal() {
    let pool = test_pool().await;
    let (portfolio, instrument) = tradeable_portfolio(&pool).await;

    let trader = user(&pool, "trader", "HUMAN").await;
    grant(&pool, trader.principal_id, portfolio, true).await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let strategy = strategy_of(&pool, owner.principal_id).await;
    grant(&pool, strategy.principal_id, portfolio, true).await;

    let responsible = |order_id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT responsible_principal_id FROM order_state WHERE order_id = $1",
            )
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (by_trader, _) = submit(&pool, &trader, portfolio, instrument).await;
    assert_eq!(responsible(by_trader).await, Some(trader.principal_id));
    let (by_strategy, _) = submit(&pool, &strategy, portfolio, instrument).await;
    assert_eq!(responsible(by_strategy).await, Some(owner.principal_id));
}

async fn grant_allocate(pool: &PgPool, principal_id: Uuid, portfolio_id: Uuid, can_trade: bool) {
    sqlx::query(
        "INSERT INTO principal_portfolio_grant \
            (id, principal_id, portfolio_id, can_trade, can_view, can_allocate) \
         VALUES ($1, $2, $3, $4, true, true)",
    )
    .bind(Uuid::new_v4())
    .bind(principal_id)
    .bind(portfolio_id)
    .bind(can_trade)
    .execute(pool)
    .await
    .expect("seed allocate grant");
}

/// A filled order by `owner` in a fresh portfolio; returns (order, portfolio).
async fn filled_order(pool: &PgPool, owner: Uuid) -> (Uuid, Uuid) {
    let (order_id, portfolio) = order(pool, owner).await;
    sqlx::query("UPDATE order_state SET cum_qty = 10, avg_px = 100, status = 'filled' WHERE order_id = $1")
        .bind(order_id)
        .execute(pool)
        .await
        .expect("fill order");
    // The fills sit on the block portfolio until allocation.
    sqlx::query(
        "INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) \
         SELECT portfolio_id, instrument_id, 10, 100, 0 FROM order_state WHERE order_id = $1",
    )
    .bind(order_id)
    .execute(pool)
    .await
    .expect("seed staging position");
    (order_id, portfolio)
}

async fn new_portfolio(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
        .bind(id)
        .bind(format!("authz-alloc-{id}"))
        .execute(pool)
        .await
        .expect("seed portfolio");
    id
}

async fn allocate(
    pool: &PgPool,
    auth: &AuthContext,
    order_id: Uuid,
    targets: &[Uuid],
) -> Result<usize, StatusCode> {
    let splits = targets
        .iter()
        .map(|p| crate::allocations::api::AllocationSplit { portfolio_id: *p, qty: 1.0 })
        .collect();
    crate::allocations::api::create_allocations(
        State(test_app_state(pool.clone())),
        Extension(auth.clone()),
        Path(order_id),
        Json(crate::allocations::api::CreateAllocations { splits }),
    )
    .await
    .map(|Json(v)| v.len())
    .map_err(|e| e.status)
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn viewer_cannot_allocate() {
    let pool = test_pool().await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let (order_id, source) = filled_order(&pool, owner.principal_id).await;
    let target = new_portfolio(&pool).await;
    // A stale can_allocate flag must not outrank the role.
    let viewer = user(&pool, "viewer", "HUMAN").await;
    grant_allocate(&pool, viewer.principal_id, source, true).await;
    grant(&pool, viewer.principal_id, target, false).await;
    assert_eq!(allocate(&pool, &viewer, order_id, &[target]).await, Err(StatusCode::FORBIDDEN));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn allocate_to_unseen_target_portfolio_is_403() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let (order_id, source) = filled_order(&pool, trader.principal_id).await;
    grant_allocate(&pool, trader.principal_id, source, true).await;
    let seen = new_portfolio(&pool).await;
    grant(&pool, trader.principal_id, seen, false).await;
    let unseen = new_portfolio(&pool).await;
    assert_eq!(
        allocate(&pool, &trader, order_id, &[seen, unseen]).await,
        Err(StatusCode::FORBIDDEN)
    );
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn trader_with_trade_grant_can_allocate_to_tradeable_targets() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let (order_id, source) = filled_order(&pool, trader.principal_id).await;
    grant_allocate(&pool, trader.principal_id, source, true).await;
    let a = new_portfolio(&pool).await;
    let b = new_portfolio(&pool).await;
    grant(&pool, trader.principal_id, a, true).await;
    grant(&pool, trader.principal_id, b, true).await;
    assert_eq!(allocate(&pool, &trader, order_id, &[a, b]).await, Ok(2));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn manual_allocation_needs_orders_create_on_targets() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let (order_id, source) = filled_order(&pool, trader.principal_id).await;
    grant_allocate(&pool, trader.principal_id, source, true).await;
    let view_only = new_portfolio(&pool).await;
    grant(&pool, trader.principal_id, view_only, false).await;
    assert_eq!(allocate(&pool, &trader, order_id, &[view_only]).await, Err(StatusCode::FORBIDDEN));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn manual_allocation_refused_while_the_order_works() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let (order_id, source) = filled_order(&pool, trader.principal_id).await;
    sqlx::query("UPDATE order_state SET status = 'partially_filled' WHERE order_id = $1")
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
    grant_allocate(&pool, trader.principal_id, source, true).await;
    let target = new_portfolio(&pool).await;
    grant(&pool, trader.principal_id, target, true).await;
    assert_eq!(allocate(&pool, &trader, order_id, &[target]).await, Err(StatusCode::CONFLICT));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn manual_allocation_refused_when_a_plan_exists() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let (order_id, source) = filled_order(&pool, trader.principal_id).await;
    grant_allocate(&pool, trader.principal_id, source, true).await;
    let target = new_portfolio(&pool).await;
    grant(&pool, trader.principal_id, target, true).await;
    let leg = crate::allocations::split::Leg { portfolio_id: target, weight: 100.0, residual: false };
    let mut conn = pool.acquire().await.unwrap();
    crate::allocations::plan::save_plan(
        &mut conn,
        order_id,
        crate::allocations::split::Mode::Percent,
        &[leg],
        trader.principal_id,
    )
    .await
    .unwrap();
    // Done, so a sweep in another test leaves it alone.
    sqlx::query("UPDATE allocation_plan SET status = 'done' WHERE order_id = $1").bind(order_id).execute(&mut *conn).await.unwrap();
    drop(conn);
    assert_eq!(allocate(&pool, &trader, order_id, &[target]).await, Err(StatusCode::CONFLICT));
}

// --- Allocation report ----------------------------------------------------

/// A filled block with a plan over `kids`, each booked 5 at 100.
async fn block_with_plan(pool: &PgPool, owner: Uuid, kids: &[Uuid]) -> Uuid {
    let (order_id, staging) = filled_order(pool, owner).await;
    grant(pool, owner, staging, true).await;
    let legs: Vec<_> = kids
        .iter()
        .enumerate()
        .map(|(i, p)| crate::allocations::split::Leg { portfolio_id: *p, weight: 50.0, residual: i == 0 })
        .collect();
    let mut conn = pool.acquire().await.unwrap();
    crate::allocations::plan::save_plan(&mut conn, order_id, crate::allocations::split::Mode::Percent, &legs, owner)
        .await
        .unwrap();
    for p in kids {
        sqlx::query(
            "INSERT INTO allocation (order_id, from_portfolio_id, to_portfolio_id, instrument_id, qty, price) \
             SELECT order_id, portfolio_id, $2, instrument_id, 5, 100 FROM order_state WHERE order_id = $1",
        )
        .bind(order_id)
        .bind(p)
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    // Already allocated, so a sweep in another test leaves it alone.
    sqlx::query("UPDATE allocation_plan SET status = 'done' WHERE order_id = $1").bind(order_id).execute(&mut *conn).await.unwrap();
    order_id
}

async fn report_call(pool: &PgPool, auth: &AuthContext, order_id: Uuid, format: Option<&str>) -> Result<(String, String, Option<String>), StatusCode> {
    use axum::response::IntoResponse;
    let q = crate::allocations::api::ReportQuery { format: format.map(String::from) };
    let res = crate::allocations::api::allocation_report(
        State(test_app_state(pool.clone())),
        Extension(auth.clone()),
        Path(order_id),
        Query(q),
    )
    .await
    .map_err(|e| e.status)?
    .into_response();
    let ctype = res.headers()[axum::http::header::CONTENT_TYPE].to_str().unwrap().to_string();
    let disp = res.headers().get(axum::http::header::CONTENT_DISPOSITION).map(|v| v.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    Ok((ctype, String::from_utf8(body.to_vec()).unwrap(), disp))
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn report_needs_view_access_on_the_block() {
    let pool = test_pool().await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let kid = new_portfolio(&pool).await;
    let order_id = block_with_plan(&pool, owner.principal_id, &[kid]).await;
    let stranger = user(&pool, "viewer", "HUMAN").await;
    assert_eq!(report_call(&pool, &stranger, order_id, None).await, Err(StatusCode::FORBIDDEN));
    // A missing order answers the same.
    assert_eq!(report_call(&pool, &stranger, Uuid::new_v4(), None).await, Err(StatusCode::FORBIDDEN));
    assert!(report_call(&pool, &owner, order_id, None).await.is_ok());
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn a_child_only_viewer_gets_no_report() {
    let pool = test_pool().await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let kid = new_portfolio(&pool).await;
    let order_id = block_with_plan(&pool, owner.principal_id, &[kid]).await;
    let viewer = user(&pool, "viewer", "HUMAN").await;
    grant(&pool, viewer.principal_id, kid, false).await;
    assert_eq!(report_call(&pool, &viewer, order_id, None).await, Err(StatusCode::FORBIDDEN));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn report_shows_only_viewable_children_as_json_and_csv() {
    let pool = test_pool().await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let (seen, hidden) = (new_portfolio(&pool).await, new_portfolio(&pool).await);
    let order_id = block_with_plan(&pool, owner.principal_id, &[seen, hidden]).await;
    let viewer = user(&pool, "viewer", "HUMAN").await;
    grant(&pool, viewer.principal_id, portfolio_of(&pool, order_id).await, false).await;
    grant(&pool, viewer.principal_id, seen, false).await;
    let (ctype, body, disp) = report_call(&pool, &viewer, order_id, None).await.unwrap();
    assert!(ctype.starts_with("application/json"), "{ctype}");
    assert!(disp.is_none());
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["legs"].as_array().unwrap().len(), 1);
    assert_eq!(json["legs"][0]["portfolio_id"], seen.to_string());
    let (ctype, body, disp) = report_call(&pool, &viewer, order_id, Some("csv")).await.unwrap();
    assert!(ctype.starts_with("text/csv"), "{ctype}");
    assert_eq!(disp.unwrap(), format!("attachment; filename=\"allocation-{order_id}.csv\""));
    assert!(body.starts_with("portfolio,weight,qty,price,notional,fee_currency,fee\n"), "{body}");
    assert!(body.contains(&format!("authz-alloc-{seen},50,5,100,500,,\n")), "{body}");
    assert!(!body.contains(&hidden.to_string()), "{body}");
    assert_eq!(report_call(&pool, &viewer, order_id, Some("xml")).await, Err(StatusCode::BAD_REQUEST));
    // the one CSV download is audited, the JSON read is not
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE actor = $1 AND action = 'export.download' AND detail->>'kind' = 'allocation_report' AND (detail->>'rows')::int = 1",
    )
    .bind(&viewer.principal_code)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
}

async fn blocks_call(pool: &PgPool, auth: &AuthContext, limit: Option<i64>, offset: Option<i64>) -> Vec<Uuid> {
    let q = crate::allocations::api::BlocksQuery { limit, offset };
    let Json(v) = crate::allocations::api::list_blocks(
        State(test_app_state(pool.clone())),
        Extension(auth.clone()),
        Query(q),
    )
    .await
    .unwrap_or_else(|e| panic!("list blocks: {}", e.status));
    v.into_iter().map(|b| b.order_id).collect()
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn block_list_shows_viewable_blocks_newest_first_with_paging() {
    let pool = test_pool().await;
    let owner = user(&pool, "trader", "HUMAN").await;
    let other = user(&pool, "trader", "HUMAN").await;
    let kid = new_portfolio(&pool).await;
    let first = block_with_plan(&pool, owner.principal_id, &[kid]).await;
    let second = block_with_plan(&pool, owner.principal_id, &[kid]).await;
    let theirs = block_with_plan(&pool, other.principal_id, &[kid]).await;
    // A plain order with no plan is not a block.
    let (plain, _) = filled_order(&pool, owner.principal_id).await;
    let all = blocks_call(&pool, &owner, Some(500), None).await;
    assert_eq!(all, vec![second, first]);
    assert!(!all.contains(&theirs) && !all.contains(&plain));
    assert_eq!(blocks_call(&pool, &owner, Some(1), None).await, vec![second]);
    assert_eq!(blocks_call(&pool, &owner, Some(1), Some(1)).await, vec![first]);
    assert!(blocks_call(&pool, &owner, Some(1), Some(2)).await.is_empty());
    // A caller with no portfolio access sees nothing.
    let stranger = user(&pool, "viewer", "HUMAN").await;
    assert!(blocks_call(&pool, &stranger, None, None).await.is_empty());
}

// --- MFA gate -------------------------------------------------------------

const MFA_REQUIRED: &str = r#"{"error":"mfa_required"}"#;

fn local(ctx: &AuthContext, mfa: bool) -> AuthContext {
    AuthContext { auth_method: AuthMethod::Local, mfa, ..ctx.clone() }
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn local_session_without_mfa_cannot_submit() {
    let pool = test_pool().await;
    let me = local(&user(&pool, "trader", "HUMAN").await, false);
    let (portfolio, instrument) = tradeable_portfolio(&pool).await;
    grant(&pool, me.principal_id, portfolio, true).await;

    let (_, req) = submit_request(portfolio, instrument);
    let err = handlers::orders_submit(State(test_app_state(pool.clone())), Extension(me.clone()), Json(req))
        .await
        .expect_err("MFA pending: refused");
    assert_eq!((err.status, err.message.as_str()), (StatusCode::FORBIDDEN, MFA_REQUIRED));

    // Cancel is an order action too.
    let order_id = order_in(&pool, me.principal_id, portfolio).await;
    assert_eq!(may_cancel(&pool, &me, order_id).await, Ok(false));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn local_session_with_mfa_can_submit() {
    let pool = test_pool().await;
    let me = local(&user(&pool, "trader", "HUMAN").await, true);
    let (portfolio, instrument) = tradeable_portfolio(&pool).await;
    grant(&pool, me.principal_id, portfolio, true).await;

    assert_eq!(submit(&pool, &me, portfolio, instrument).await.1, StatusCode::SERVICE_UNAVAILABLE, "authorized; only routing fails");
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn local_session_without_mfa_can_read_orders() {
    let pool = test_pool().await;
    let me = local(&user(&pool, "trader", "HUMAN").await, false);
    let (mine, portfolio) = order(&pool, me.principal_id).await;
    grant(&pool, me.principal_id, portfolio, true).await;

    assert!(listed(&pool, &me).await.contains(&mine));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn api_key_unaffected_by_mfa_gate() {
    let pool = test_pool().await;
    let human = user(&pool, "trader", "HUMAN").await;
    let key = AuthContext::machine(human.principal_id, human.principal_code.clone());
    assert!(!key.mfa);
    let (portfolio, instrument) = tradeable_portfolio(&pool).await;
    grant(&pool, key.principal_id, portfolio, true).await;

    assert_eq!(submit(&pool, &key, portfolio, instrument).await.1, StatusCode::SERVICE_UNAVAILABLE);
}

fn oidc_login(claims: serde_json::Value, require_amr: &[&str]) -> AuthContext {
    let required: Vec<String> = require_amr.iter().map(|s| s.to_string()).collect();
    AuthContext {
        principal_id: Uuid::new_v4(),
        principal_code: "oidc-user".into(),
        auth_method: AuthMethod::Oidc,
        mfa: crate::oidc::amr_satisfied(&claims, &required),
    }
}

#[test]
fn oidc_session_ok_when_no_amr_required() {
    let ctx = oidc_login(serde_json::json!({}), &[]);
    assert!(crate::authz::require_mfa(&ctx).is_ok(), "the IdP's own policy is trusted");
}

#[test]
fn oidc_session_refused_when_amr_required_and_missing() {
    for claims in [serde_json::json!({}), serde_json::json!({ "amr": ["pwd"] }), serde_json::json!({ "amr": "mfa" })] {
        let err = crate::authz::require_mfa(&oidc_login(claims.clone(), &["mfa"])).expect_err("amr missing");
        assert_eq!((err.status, err.message.as_str()), (StatusCode::FORBIDDEN, MFA_REQUIRED), "{claims}");
    }
    let partial = oidc_login(serde_json::json!({ "amr": ["pwd"] }), &["pwd", "otp"]);
    assert!(crate::authz::require_mfa(&partial).is_err(), "every listed value is required");
    let full = oidc_login(serde_json::json!({ "amr": ["pwd", "otp"] }), &["pwd", "otp"]);
    assert!(crate::authz::require_mfa(&full).is_ok());
}

#[test]
fn admin_mutation_needs_mfa() {
    use axum::http::Method;
    let admin = |auth_method, mfa| AuthContext { principal_id: Uuid::new_v4(), principal_code: "a".into(), auth_method, mfa };
    let gate = crate::auth::admin_mfa_gate;

    let err = gate(&Method::POST, &admin(AuthMethod::Local, false)).expect_err("local, no TOTP");
    assert_eq!((err.status, err.message.as_str()), (StatusCode::FORBIDDEN, MFA_REQUIRED));
    assert!(gate(&Method::DELETE, &admin(AuthMethod::Oidc, false)).is_err(), "OIDC without required amr");
    assert!(gate(&Method::GET, &admin(AuthMethod::Local, false)).is_ok(), "reads need no MFA");
    assert!(gate(&Method::PUT, &admin(AuthMethod::Local, true)).is_ok());
    assert!(gate(&Method::POST, &crate::admin_bootstrap::host_context()).is_ok(), "host-cli is a machine credential");
}

async fn access(pool: &PgPool, principal: Uuid, portfolio: Uuid, level: &str) {
    sqlx::query("INSERT INTO portfolio_person_access (portfolio_id, principal_id, access) VALUES ($1, $2, $3)")
        .bind(portfolio)
        .bind(principal)
        .bind(level)
        .execute(pool)
        .await
        .expect("seed access");
}

#[tokio::test]
#[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
async fn compliance_admin_routes_need_admin() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let pool = test_pool().await;
    let state = crate::strategies::test_support::state(pool.clone());
    let app = crate::compliance_api::admin_routes()
        .layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::admin_middleware))
        .with_state(state.clone());
    let cookie = crate::sessions::cookie_name(&state.session_config.cookie_policy);
    let ttl = crate::sessions::SessionTtl::default();
    let portfolio = Uuid::new_v4();
    let paths = [
        ("GET", "/admin/restricted-instruments".to_string(), ""),
        ("PUT", "/admin/restricted-instruments/1".to_string(), r#"{"mode":"BLOCK"}"#),
        ("DELETE", "/admin/restricted-instruments/1".to_string(), ""),
        ("GET", format!("/admin/portfolios/{portfolio}/compliance"), ""),
        ("PUT", format!("/admin/portfolios/{portfolio}/compliance"), r#"{"rules":[],"approval":null}"#),
    ];
    let send = |token: String, (method, path, body): (&str, String, &str)| {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", format!("{cookie}={token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        app.clone().oneshot(req)
    };
    // Every role below admin gets 403, a pm and a viewer included.
    for role in ["trader", "pm", "viewer"] {
        let who = user(&pool, role, "HUMAN").await;
        let session = crate::sessions::create_session(&pool, who.principal_id, crate::sessions::AuthMethod::Local, true, &ttl, None).await.unwrap();
        for p in &paths {
            let res = send(session.plaintext.clone(), (p.0, p.1.clone(), p.2)).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{role} {} {}", p.0, p.1);
        }
    }
    let admin = user(&pool, "trader", "HUMAN").await;
    sqlx::query("INSERT INTO principal_admin (principal_id, granted_by) VALUES ($1, 'test')").bind(admin.principal_id).execute(&pool).await.unwrap();
    let session = crate::sessions::create_session(&pool, admin.principal_id, crate::sessions::AuthMethod::Local, true, &ttl, None).await.unwrap();
    let res = send(session.plaintext.clone(), (paths[0].0, paths[0].1.clone(), paths[0].2)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    // Past the guard: an unknown portfolio is 404, not 403.
    let res = send(session.plaintext, (paths[3].0, paths[3].1.clone(), paths[3].2)).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
async fn non_admin_is_refused() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let pool = test_pool().await;
    let state = crate::strategies::test_support::state(pool.clone());
    let app = crate::jobs::api::admin_routes()
        .layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::admin_middleware))
        .with_state(state.clone());
    let cookie = crate::sessions::cookie_name(&state.session_config.cookie_policy);
    let ttl = crate::sessions::SessionTtl::default();
    let paths = ["/admin/jobs/scheduled", "/admin/jobs/scheduled/anything/runs"];
    let status = |token: Option<String>, path: &'static str| {
        let mut req = Request::builder().uri(path);
        if let Some(t) = token {
            req = req.header("cookie", format!("{cookie}={t}"));
        }
        let app = app.clone();
        async move { app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status() }
    };
    for path in paths {
        assert_eq!(status(None, path).await, StatusCode::UNAUTHORIZED, "no token {path}");
    }
    for role in ["trader", "pm", "viewer"] {
        let who = user(&pool, role, "HUMAN").await;
        let session = crate::sessions::create_session(&pool, who.principal_id, crate::sessions::AuthMethod::Local, true, &ttl, None).await.unwrap();
        for path in paths {
            assert_eq!(status(Some(session.plaintext.clone()), path).await, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
async fn approvals_routes_need_orders_approve() {
    use crate::compliance_api::{approve, reject, RejectBody};
    let (state, owner, pf, inst, _venue) = crate::order_entry::tests::synthetic_world("AUTHAP").await;
    let pool = state.pool().clone();
    let id: Uuid = crate::order_entry::tests::held_order(&state, &owner, pf, inst).await.parse().unwrap();

    let refused = |res: Result<_, crate::handlers::ApiError>| res.map(|_: ()| ()).unwrap_err().status;
    let other = user(&pool, "pm", "HUMAN").await;
    let (_, other_pf) = order(&pool, other.principal_id).await;
    access(&pool, other.principal_id, other_pf, "manage").await; // approver elsewhere only
    let trader = user(&pool, "trader", "HUMAN").await;
    access(&pool, trader.principal_id, pf, "trade").await;
    for who in [&other, &trader] {
        let a = approve(State(state.clone()), Extension(who.clone()), Path(id)).await.map(|_| ());
        assert_eq!(refused(a), StatusCode::FORBIDDEN);
        let r = reject(State(state.clone()), Extension(who.clone()), Path(id), Json(RejectBody { reason: "x".into() })).await.map(|_| ());
        assert_eq!(refused(r), StatusCode::FORBIDDEN);
    }
    // Same answer for an order that does not exist.
    let a = approve(State(state.clone()), Extension(trader.clone()), Path(Uuid::new_v4())).await.map(|_| ());
    assert_eq!(refused(a), StatusCode::FORBIDDEN);
    // An approver on the portfolio passes the guard (and the order is canceled).
    let pm = user(&pool, "pm", "HUMAN").await;
    access(&pool, pm.principal_id, pf, "manage").await;
    let ok = reject(State(state.clone()), Extension(pm), Path(id), Json(RejectBody { reason: "no".into() })).await.unwrap();
    assert_eq!(ok, StatusCode::NO_CONTENT);
}

#[tokio::test]
#[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
async fn viewer_and_trader_get_an_empty_approvals_list() {
    let pool = test_pool().await;
    let state = test_app_state(pool.clone());
    let (_, pf) = order(&pool, user(&pool, "trader", "HUMAN").await.principal_id).await;
    for (role, level) in [("viewer", "view"), ("trader", "trade")] {
        let who = user(&pool, role, "HUMAN").await;
        access(&pool, who.principal_id, pf, level).await;
        let Json(list) = crate::compliance_api::list_approvals(State(state.clone()), Extension(who)).await.unwrap();
        assert!(list.is_empty(), "{role}");
    }
    let pm = user(&pool, "pm", "HUMAN").await;
    access(&pool, pm.principal_id, pf, "manage").await;
    assert!(crate::compliance_api::list_approvals(State(state), Extension(pm)).await.is_ok());
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn manual_allocation_unknown_order_is_403_and_bad_targets_are_422() {
    let pool = test_pool().await;
    let trader = user(&pool, "trader", "HUMAN").await;
    let target = new_portfolio(&pool).await;
    grant(&pool, trader.principal_id, target, true).await;
    assert_eq!(allocate(&pool, &trader, Uuid::new_v4(), &[target]).await, Err(StatusCode::FORBIDDEN));

    let (order_id, source) = filled_order(&pool, trader.principal_id).await;
    grant_allocate(&pool, trader.principal_id, source, true).await;
    assert_eq!(allocate(&pool, &trader, order_id, &[source]).await, Err(StatusCode::UNPROCESSABLE_ENTITY));
    let tiny = |qty| {
        let (pool, trader) = (pool.clone(), trader.clone());
        async move {
            crate::allocations::api::create_allocations(
                State(test_app_state(pool)),
                Extension(trader),
                Path(order_id),
                Json(crate::allocations::api::CreateAllocations {
                    splits: vec![crate::allocations::api::AllocationSplit { portfolio_id: target, qty }],
                }),
            )
            .await
            .map(|_| ())
            .map_err(|e| e.status)
        }
    };
    assert_eq!(tiny(1e-10).await, Err(StatusCode::UNPROCESSABLE_ENTITY));
    assert_eq!(tiny(f64::INFINITY).await, Err(StatusCode::UNPROCESSABLE_ENTITY));
}

fn statement_request(
    pool: &PgPool,
    who: &AuthContext,
    portfolio: Uuid,
    date: Option<&str>,
) -> impl std::future::Future<Output = Result<(), (StatusCode, String)>> {
    let state = test_app_state(pool.clone());
    let auth = who.clone();
    let q = crate::statements::api::StatementQuery { date: date.map(str::to_string), format: None, section: None };
    async move {
        crate::statements::api::get_statement(State(state), Extension(auth), Path(portfolio), Query(q))
            .await
            .map(|_| ())
            .map_err(|e| (e.status, e.message))
    }
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn statement_needs_positions_view() {
    let pool = test_pool().await;
    let me = user(&pool, "trader", "HUMAN").await;
    let nobody = user(&pool, "trader", "HUMAN").await;
    let (_, other) = order(&pool, nobody.principal_id).await;
    let (_, mine) = order(&pool, me.principal_id).await;
    grant(&pool, me.principal_id, mine, false).await;
    let date = Some("2026-11-02");

    assert_eq!(statement_request(&pool, &me, mine, date).await, Ok(()));
    // another portfolio and an unknown one give the same answer
    let forbidden = statement_request(&pool, &me, other, date).await;
    let unknown = statement_request(&pool, &me, Uuid::new_v4(), date).await;
    assert_eq!(forbidden.as_ref().err().map(|e| e.0), Some(StatusCode::FORBIDDEN));
    assert_eq!(forbidden, unknown);
    // no grant at all
    let stranger = user(&pool, "trader", "HUMAN").await;
    assert_eq!(statement_request(&pool, &stranger, mine, date).await.err().map(|e| e.0), Some(StatusCode::FORBIDDEN));
}

#[tokio::test]
#[ignore = "needs a live Postgres; run with --ignored"]
async fn today_and_a_bad_date_are_refused() {
    let pool = test_pool().await;
    let me = user(&pool, "trader", "HUMAN").await;
    let (_, mine) = order(&pool, me.principal_id).await;
    grant(&pool, me.principal_id, mine, false).await;
    let today = chrono::Utc::now().date_naive();
    let tomorrow = today + chrono::Duration::days(1);
    let yesterday = today - chrono::Duration::days(1);
    for d in [today, tomorrow] {
        let r = statement_request(&pool, &me, mine, Some(&d.to_string())).await;
        assert_eq!(r, Err((StatusCode::UNPROCESSABLE_ENTITY, "the day is not finished".to_string())), "{d}");
    }
    for d in [Some("garbage"), Some("2026-13-40"), None] {
        let r = statement_request(&pool, &me, mine, d).await;
        assert_eq!(r.err().map(|e| e.0), Some(StatusCode::BAD_REQUEST), "{d:?}");
    }
    assert_eq!(statement_request(&pool, &me, mine, Some(&yesterday.to_string())).await, Ok(()));
}

// --- TCA ------------------------------------------------------------------

mod tca {
    use super::*;
    use crate::tca::api::{get_order_tca, get_tca, TcaQuery};
    use axum::response::IntoResponse;

    /// A stored result for `order` (the instrument text is the symbol).
    async fn stored(pool: &PgPool, order_id: Uuid, symbol: &str, currency: &str, arrival_bps: Option<f64>) {
        sqlx::query(
            "INSERT INTO order_tca (order_id, portfolio_id, instrument_id, side, filled_qty, avg_px, notional, currency, \
                    vwap_from, vwap_to, slippage_arrival_bps) \
             SELECT order_id, portfolio_id, $2, 'buy', 1, 100, 100, $3, now(), now(), $4 FROM order_state WHERE order_id = $1",
        )
        .bind(order_id)
        .bind(symbol)
        .bind(currency)
        .bind(arrival_bps)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn order_call(pool: &PgPool, auth: &AuthContext, id: Uuid) -> Result<serde_json::Value, StatusCode> {
        let res = get_order_tca(State(test_app_state(pool.clone())), Extension(auth.clone()), Path(id)).await.map_err(|e| e.status)?;
        Ok(serde_json::from_slice(&body_of(res).await.1).unwrap())
    }

    async fn body_of(res: axum::response::Response) -> (String, Vec<u8>) {
        let ctype = res.headers()[axum::http::header::CONTENT_TYPE].to_str().unwrap().to_string();
        (ctype, axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec())
    }

    async fn summary(pool: &PgPool, auth: &AuthContext, group: &str, format: Option<&str>, range: (Option<&str>, Option<&str>)) -> Result<(String, String), StatusCode> {
        let date = |d: Option<&str>| d.map(|d| d.parse().unwrap());
        let q = TcaQuery {
            from: date(range.0),
            to: date(range.1),
            portfolio_id: None,
            group: Some(group.to_string()),
            format: format.map(String::from),
        };
        let res = get_tca(State(test_app_state(pool.clone())), Extension(auth.clone()), Query(q)).await.map_err(|e| e.status)?;
        let (ctype, body) = body_of(res.into_response()).await;
        Ok((ctype, String::from_utf8(body).unwrap()))
    }

    async fn json(pool: &PgPool, auth: &AuthContext, group: &str) -> Vec<serde_json::Value> {
        let (_, body) = summary(pool, auth, group, None, (None, None)).await.unwrap();
        serde_json::from_str(&body).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn tca_order_needs_view_access_on_the_order() {
        let pool = test_pool().await;
        let owner = user(&pool, "trader", "HUMAN").await;
        let (order_id, pf) = order(&pool, owner.principal_id).await;
        grant(&pool, owner.principal_id, pf, true).await;
        let stranger = user(&pool, "viewer", "HUMAN").await;
        assert_eq!(order_call(&pool, &stranger, order_id).await, Err(StatusCode::FORBIDDEN));
        // an unknown order answers the same
        assert_eq!(order_call(&pool, &stranger, Uuid::new_v4()).await, Err(StatusCode::FORBIDDEN));
        let pending = order_call(&pool, &owner, order_id).await.unwrap();
        assert_eq!(pending["status"], "pending");
        sqlx::query("UPDATE order_state SET status = 'canceled' WHERE order_id = $1").bind(order_id).execute(&pool).await.unwrap();
        let never = order_call(&pool, &owner, order_id).await.unwrap();
        assert_eq!((never["status"].as_str(), never["reason"].as_str()), (Some("not_measured"), Some("no fills")));
        stored(&pool, order_id, "AAA", "USD", Some(12.5)).await;
        let done = order_call(&pool, &owner, order_id).await.unwrap();
        assert_eq!((done["symbol"].as_str(), done["slippage_arrival_bps"].as_f64()), (Some("AAA"), Some(12.5)));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn tca_summary_lists_only_viewable_portfolios() {
        let pool = test_pool().await;
        let owner = user(&pool, "trader", "HUMAN").await;
        let (mine, mine_pf) = order(&pool, owner.principal_id).await;
        let (theirs, _) = order(&pool, owner.principal_id).await;
        stored(&pool, mine, "AAA", "USD", Some(10.0)).await;
        stored(&pool, theirs, "BBB", "USD", Some(50.0)).await;
        let viewer = user(&pool, "viewer", "HUMAN").await;
        grant(&pool, viewer.principal_id, mine_pf, false).await;
        let rows = json(&pool, &viewer, "order").await;
        assert_eq!(rows.iter().map(|r| r["order_id"].as_str().unwrap()).collect::<Vec<_>>(), vec![mine.to_string()]);
        let by_portfolio = json(&pool, &viewer, "portfolio").await;
        assert_eq!(by_portfolio.len(), 1);
        assert_eq!(by_portfolio[0]["arrival_bps"], 10.0);
        // a viewer with no grant sees nothing
        let nobody = user(&pool, "viewer", "HUMAN").await;
        assert!(json(&pool, &nobody, "strategy").await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn group_strategy_uses_the_strategy_of_the_portfolio_and_none_otherwise() {
        let pool = test_pool().await;
        let owner = user(&pool, "trader", "HUMAN").await;
        let service = user(&pool, "strategy", "STRATEGY").await;
        let (with, with_pf) = order(&pool, owner.principal_id).await;
        let (without, without_pf) = order(&pool, owner.principal_id).await;
        let code = format!("tca-{}", Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO strategy (code, name, portfolio_id, owner_principal_id, principal_id, sender_comp_id, target_comp_id) \
             VALUES ($1, $1, $2, $3, $4, $1, 'OMS')",
        )
        .bind(&code)
        .bind(with_pf)
        .bind(owner.principal_id)
        .bind(service.principal_id)
        .execute(&pool)
        .await
        .unwrap();
        stored(&pool, with, "AAA", "USD", Some(10.0)).await;
        stored(&pool, without, "BBB", "USD", Some(30.0)).await;
        let viewer = user(&pool, "viewer", "HUMAN").await;
        grant(&pool, viewer.principal_id, with_pf, false).await;
        grant(&pool, viewer.principal_id, without_pf, false).await;
        let rows = json(&pool, &viewer, "strategy").await;
        let by: std::collections::BTreeMap<_, _> = rows.iter().map(|r| (r["group"].as_str().map(String::from), r["arrival_bps"].as_f64())).collect();
        assert_eq!(by.get(&Some(code)), Some(&Some(10.0)));
        assert_eq!(by.get(&None), Some(&Some(30.0)));
        assert_eq!(by.len(), 2);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn summary_never_mixes_currencies() {
        let pool = test_pool().await;
        let owner = user(&pool, "trader", "HUMAN").await;
        let (a, pf) = order(&pool, owner.principal_id).await;
        let b = seed_order_in(&pool, owner.principal_id, pf).await;
        stored(&pool, a, "AAA", "USD", Some(10.0)).await;
        stored(&pool, b, "BBB", "EUR", Some(30.0)).await;
        let viewer = user(&pool, "viewer", "HUMAN").await;
        grant(&pool, viewer.principal_id, pf, false).await;
        let rows = json(&pool, &viewer, "portfolio").await;
        let got: Vec<_> = rows.iter().map(|r| (r["currency"].as_str().unwrap(), r["arrival_bps"].as_f64().unwrap())).collect();
        assert_eq!(got, vec![("EUR", 30.0), ("USD", 10.0)]);
    }

    /// Another order in the same portfolio.
    async fn seed_order_in(pool: &PgPool, owner: Uuid, portfolio: Uuid) -> Uuid {
        let (other, _) = order(pool, owner).await;
        sqlx::query("UPDATE order_state SET portfolio_id = $2 WHERE order_id = $1").bind(other).bind(portfolio).execute(pool).await.unwrap();
        other
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn tca_csv_has_a_header_and_guards_cells() {
        let pool = test_pool().await;
        let owner = user(&pool, "trader", "HUMAN").await;
        let (id, pf) = order(&pool, owner.principal_id).await;
        stored(&pool, id, "=1+1", "USD", None).await;
        let viewer = user(&pool, "viewer", "HUMAN").await;
        grant(&pool, viewer.principal_id, pf, false).await;
        let (ctype, body) = summary(&pool, &viewer, "order", Some("csv"), (None, None)).await.unwrap();
        assert_eq!(ctype, "text/csv; charset=utf-8");
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("order_id,portfolio,strategy,symbol,"));
        assert!(lines[1].contains(",'=1+1,"));
        let (_, body) = summary(&pool, &viewer, "portfolio", Some("csv"), (None, None)).await.unwrap();
        assert_eq!(body.lines().next(), Some("group,currency,orders,measured_arrival,measured_vwap,arrival_bps,vwap_bps"));
        assert_eq!(body.lines().count(), 2);
        let kinds: Vec<String> = sqlx::query_scalar("SELECT detail->>'kind' FROM audit_event WHERE actor = $1 AND action = 'export.download' ORDER BY id")
            .bind(&viewer.principal_code)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(kinds, ["tca_orders", "tca_portfolio"]);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn bad_group_or_range_is_400() {
        let pool = test_pool().await;
        let u = user(&pool, "viewer", "HUMAN").await;
        let bad = Err(StatusCode::BAD_REQUEST);
        assert_eq!(summary(&pool, &u, "desk", None, (None, None)).await, bad);
        assert_eq!(summary(&pool, &u, "order", Some("xml"), (None, None)).await, bad);
        assert_eq!(summary(&pool, &u, "order", None, (Some("2026-01-01"), Some("2027-01-02"))).await, bad);
        assert_eq!(summary(&pool, &u, "order", None, (Some("2026-02-01"), Some("2026-01-01"))).await, bad);
        // 366 days is the most
        assert!(summary(&pool, &u, "order", None, (Some("2026-01-01"), Some("2026-12-31"))).await.is_ok());
    }
}

// --- CSV exports ----------------------------------------------------------

mod exports {
    use super::*;
    use crate::positions::tests::db::{book, drop_book, fill, t};
    use crate::statements::api::{export_fees, export_trades, get_statement, ExportQuery, StatementQuery};
    use axum::response::Response;

    type Out = Result<Response, (StatusCode, String)>;

    async fn statement(pool: &PgPool, who: &AuthContext, pf: Uuid, date: &str, format: Option<&str>, section: Option<&str>) -> Out {
        let q = StatementQuery { date: Some(date.into()), format: format.map(Into::into), section: section.map(Into::into) };
        get_statement(State(test_app_state(pool.clone())), Extension(who.clone()), Path(pf), Query(q))
            .await
            .map_err(|e| (e.status, e.message))
    }

    async fn range(pool: &PgPool, who: &AuthContext, pf: Uuid, kind: &str, from: &str, to: &str, format: Option<&str>) -> Out {
        let q = ExportQuery { from: Some(from.into()), to: Some(to.into()), format: format.map(Into::into) };
        let (state, auth) = (State(test_app_state(pool.clone())), Extension(who.clone()));
        let r = if kind == "trades" { export_trades(state, auth, Path(pf), Query(q)).await } else { export_fees(state, auth, Path(pf), Query(q)).await };
        r.map_err(|e| (e.status, e.message))
    }

    async fn body(r: Response) -> String {
        String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
    }

    async fn audit_rows(pool: &PgPool, actor: &str) -> Vec<serde_json::Value> {
        sqlx::query_scalar("SELECT detail FROM audit_event WHERE actor = $1 AND action = 'export.download' ORDER BY id")
            .bind(actor)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn every_download_writes_an_audit_row() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        let me = user(&pool, "trader", "HUMAN").await;
        grant(&pool, me.principal_id, b.portfolio, false).await;
        fill(&pool, &b, crate::domain::orders::state::OrderSide::Buy, "au1", 3.0, 123.0, t(100)).await;
        fill(&pool, &b, crate::domain::orders::state::OrderSide::Buy, "au2", 1.0, 124.0, t(200)).await;

        let r = range(&pool, &me, b.portfolio, "trades", "2026-11-01", "2026-11-01", Some("csv")).await.unwrap();
        assert_eq!(r.headers()["content-type"], "text/csv; charset=utf-8");
        let csv_body = body(r).await;
        assert!(csv_body.contains("au1"));
        // an empty range is audited too
        range(&pool, &me, b.portfolio, "fees", "2026-11-05", "2026-11-06", Some("csv")).await.unwrap();
        statement(&pool, &me, b.portfolio, "2026-11-01", Some("csv"), Some("trades")).await.unwrap();

        let rows = audit_rows(&pool, &me.principal_code).await;
        let (t1, t2, t3) = (&rows[0], &rows[1], &rows[2]);
        assert_eq!(rows.len(), 3);
        assert_eq!((t1["kind"].as_str(), t1["rows"].as_i64()), (Some("trades"), Some(2)));
        assert_eq!((t2["kind"].as_str(), t2["rows"].as_i64()), (Some("fees"), Some(0)));
        assert_eq!((t3["kind"].as_str(), t3["rows"].as_i64()), (Some("statement_trades"), Some(2)));
        assert_eq!(t1["portfolio_id"], b.portfolio.to_string());
        assert_eq!((t1["from"].as_str(), t1["to"].as_str()), (Some("2026-11-01"), Some("2026-11-01")));
        // the target column is empty and the data is not in the row
        let target: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_event WHERE actor = $1 AND target_principal_id IS NOT NULL")
            .bind(&me.principal_code)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(target, 0);
        let all = serde_json::to_string(&rows).unwrap();
        assert!(!all.contains("au1") && !all.contains("123"));
        sqlx::query("DELETE FROM principal_portfolio_grant WHERE portfolio_id = $1").bind(b.portfolio).execute(&pool).await.unwrap();
        drop_book(&pool, &b).await;
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_json_read_writes_none() {
        let pool = test_pool().await;
        let me = user(&pool, "trader", "HUMAN").await;
        let (_, pf) = order(&pool, me.principal_id).await;
        grant(&pool, me.principal_id, pf, false).await;
        for kind in ["trades", "fees"] {
            range(&pool, &me, pf, kind, "2026-11-01", "2026-11-02", None).await.unwrap();
            range(&pool, &me, pf, kind, "2026-11-01", "2026-11-02", Some("json")).await.unwrap();
        }
        statement(&pool, &me, pf, "2026-11-01", None, None).await.unwrap();
        assert!(audit_rows(&pool, &me.principal_code).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn csv_needs_the_same_grant_as_json() {
        let pool = test_pool().await;
        let owner = user(&pool, "trader", "HUMAN").await;
        let (_, pf) = order(&pool, owner.principal_id).await;
        let stranger = user(&pool, "trader", "HUMAN").await;
        let status = |r: Out| r.err().map(|e| e.0);
        for f in [None, Some("csv")] {
            assert_eq!(status(range(&pool, &stranger, pf, "trades", "2026-11-01", "2026-11-02", f).await), Some(StatusCode::FORBIDDEN));
            assert_eq!(status(range(&pool, &stranger, pf, "fees", "2026-11-01", "2026-11-02", f).await), Some(StatusCode::FORBIDDEN));
            let s = f.map(|_| "trades");
            assert_eq!(status(statement(&pool, &stranger, pf, "2026-11-01", f, s).await), Some(StatusCode::FORBIDDEN));
        }
        // an unknown portfolio looks the same
        let r = range(&pool, &stranger, Uuid::new_v4(), "trades", "2026-11-01", "2026-11-02", Some("csv")).await;
        assert_eq!(status(r), Some(StatusCode::FORBIDDEN));
        assert!(audit_rows(&pool, &stranger.principal_code).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_section_is_required_for_csv() {
        let pool = test_pool().await;
        let me = user(&pool, "trader", "HUMAN").await;
        let (_, pf) = order(&pool, me.principal_id).await;
        grant(&pool, me.principal_id, pf, false).await;
        for sec in [None, Some("all"), Some("")] {
            let r = statement(&pool, &me, pf, "2026-11-01", Some("csv"), sec).await;
            assert_eq!(r.err().map(|e| e.0), Some(StatusCode::BAD_REQUEST), "{sec:?}");
        }
        let r = statement(&pool, &me, pf, "2026-11-01", Some("xml"), None).await;
        assert_eq!(r.err().map(|e| e.0), Some(StatusCode::BAD_REQUEST));
        for sec in ["summary", "positions", "trades", "fees"] {
            assert!(statement(&pool, &me, pf, "2026-11-01", Some("csv"), Some(sec)).await.is_ok(), "{sec}");
        }
        assert_eq!(audit_rows(&pool, &me.principal_code).await.len(), 4);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_range_over_366_days_is_400() {
        let pool = test_pool().await;
        let me = user(&pool, "trader", "HUMAN").await;
        let (_, pf) = order(&pool, me.principal_id).await;
        grant(&pool, me.principal_id, pf, false).await;
        let bad = Some(StatusCode::BAD_REQUEST);
        let status = |r: Out| r.err().map(|e| e.0);
        assert_eq!(status(range(&pool, &me, pf, "trades", "2026-01-01", "2027-01-02", Some("csv")).await), bad);
        assert_eq!(status(range(&pool, &me, pf, "fees", "2026-02-01", "2026-01-01", None).await), bad);
        assert_eq!(status(range(&pool, &me, pf, "fees", "garbage", "2026-01-01", None).await), bad);
        assert_eq!(status(range(&pool, &me, pf, "fees", "2026-01-01", "2026-01-02", Some("xml")).await), bad);
        // 366 days is the most
        assert!(range(&pool, &me, pf, "trades", "2026-01-01", "2026-12-31", None).await.is_ok());
        assert!(audit_rows(&pool, &me.principal_code).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn the_filename_is_safe() {
        let pool = test_pool().await;
        let me = user(&pool, "trader", "HUMAN").await;
        let (id, pf) = order(&pool, me.principal_id).await;
        grant(&pool, me.principal_id, pf, false).await;
        let _ = id;
        let code = format!("a\"b/../{}", Uuid::new_v4().simple());
        sqlx::query("UPDATE portfolio SET code = $2 WHERE id = $1").bind(pf).bind(&code).execute(&pool).await.unwrap();
        let r = statement(&pool, &me, pf, "2026-11-01", Some("csv"), Some("summary")).await.unwrap();
        let d = r.headers()["content-disposition"].to_str().unwrap().to_string();
        assert!(d.starts_with("attachment; filename=\"statement-a_b_.._"), "{d}");
        assert!(d.ends_with("-2026-11-01-summary.csv\""), "{d}");
        assert_eq!(d.matches('"').count(), 2);
        let r = range(&pool, &me, pf, "trades", "2026-11-01", "2026-11-02", Some("csv")).await.unwrap();
        assert_eq!(r.headers()["content-disposition"].to_str().unwrap().matches('"').count(), 2);
    }
}
