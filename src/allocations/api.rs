//! Manual allocation of a finished order. A block with a plan is allocated by the plan, not here.

use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{query_scalar, Row};
use uuid::Uuid;

use super::apply::{apply, load_block, ApplyError};
use super::plan::load_plan;
use super::report::{self, Report};
use super::split::{in_range, to_units};
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::handlers::{forbidden, internal, require_order_grant, ApiError, OrderAccess};

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AllocationSplit {
    pub portfolio_id: Uuid,
    pub qty: f64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateAllocations {
    pub splits: Vec<AllocationSplit>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Allocation {
    pub id: Uuid,
    pub order_id: Uuid,
    pub from_portfolio_id: Uuid,
    pub to_portfolio_id: Uuid,
    pub instrument_id: String,
    pub qty: f64,
    pub price: f64,
    pub created_at: DateTime<Utc>,
}

fn api_err(status: StatusCode, message: &str) -> ApiError {
    ApiError { status, message: message.to_string() }
}

/// Allocate a finished order's fills across portfolios
#[utoipa::path(
    post, path = "/orders/{id}/allocations", tag = "orders",
    params(("id" = Uuid, Path, description = "Block order ID")),
    request_body = CreateAllocations,
    responses(
        (status = 200, description = "Allocated", body = [Allocation]),
        (status = 403, description = "Unknown order, no allocate grant on the block portfolio, or no order right on a target"),
                (status = 409, description = "The order still works, or it has an allocation plan"),
        (status = 422, description = "Nothing filled, over-allocation, or invalid target"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn create_allocations(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id): Path<Uuid>,
    Json(req): Json<CreateAllocations>,
) -> Result<Json<Vec<Allocation>>, ApiError> {
    authz::require_mfa(&auth)?;
    let pool = state.pool();
    let err422 = |m: &str| api_err(StatusCode::UNPROCESSABLE_ENTITY, m);
    let err409 = |m: &str| api_err(StatusCode::CONFLICT, m);

    // Access first, with no transaction open. An unknown order and an order the
    // caller may not use answer the same 403.
    let fail = |e| internal("failed to check allocation access", e);
    let block_portfolio: Uuid = query_scalar("SELECT portfolio_id FROM order_state WHERE order_id = $1")
        .bind(order_id)
        .fetch_optional(pool)
        .await
        .map_err(fail)?
        .ok_or_else(forbidden)?;
    // The role may trade the block portfolio, the grant carries can_allocate
    // there, and the caller may see the order.
    let can_allocate: bool = query_scalar(
        "SELECT EXISTS (SELECT 1 FROM portfolio_access \
         WHERE principal_id = $1 AND portfolio_id = $2 AND can_allocate = true)",
    )
    .bind(auth.principal_id)
    .bind(block_portfolio)
    .fetch_one(pool)
    .await
    .map_err(fail)?;
    let may_trade = authz::check(pool, auth.principal_id, Permission::OrdersCreate, block_portfolio)
        .await
        .map_err(fail)?;
    match may_trade {
        Ok(()) if can_allocate => {}
        Err(authz::Denied::Grant(key)) if can_allocate => return Err(authz::not_granted(key)),
        _ => return Err(forbidden()),
    }
    authz::require_grant(pool, &auth, crate::access_grants::GrantKey::Allocate).await?;
    require_order_grant(pool, auth.principal_id, order_id, OrderAccess::View).await?;
    // Every target gets positions in its own book, so the caller must be able to trade there.
    let mut target_ids: Vec<Uuid> = req.splits.iter().map(|s| s.portfolio_id).collect();
    target_ids.sort();
    target_ids.dedup();
    for target in &target_ids {
        if !authz::allowed(pool, auth.principal_id, Permission::OrdersCreate, *target).await.map_err(fail)? {
            return Err(forbidden());
        }
    }

    // Then the transaction, which holds the block row until the end.
    let mut tx = pool.begin().await.map_err(|e| internal("tx begin", e))?;
    let block = load_block(&mut tx, order_id)
        .await
        .map_err(|e| internal("failed to load order", e))?
        .ok_or_else(forbidden)?;

    // State: a plan owns the allocation, and an order that still works may fill more.
    if load_plan(&mut tx, order_id).await.map_err(|e| internal("failed to load plan", e))?.is_some() {
        return Err(err409("the order has an allocation plan"));
    }
    if !block.status.is_terminal() {
        return Err(err409("the order is not finished"));
    }

    if req.splits.is_empty() {
        return Err(err422("no splits provided"));
    }
    if req.splits.iter().any(|s| !in_range(s.qty) || s.qty <= 0.0 || to_units(s.qty) == 0) {
        return Err(err422("split qty must be > 0 and at least 1e-8"));
    }
    if target_ids.contains(&block.portfolio_id) {
        return Err(err422("a split cannot target the block portfolio"));
    }
    let existing: i64 = query_scalar("SELECT count(*) FROM portfolio WHERE id = ANY($1)")
        .bind(&target_ids)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| internal("failed to check portfolios", e))?;
    if existing != target_ids.len() as i64 {
        return Err(err422("a target portfolio does not exist"));
    }

    let parts: Vec<(Uuid, f64)> = req.splits.iter().map(|s| (s.portfolio_id, s.qty)).collect();
    let created = apply(&mut tx, &block, &parts).await.map_err(|e| match e {
        ApplyError::NotTerminal => err409("the order is not finished"),
        ApplyError::NothingFilled => err422("order has no filled quantity to allocate"),
        ApplyError::NoPrice => err422("order has no fill price"),
        ApplyError::Over { .. } => err422("over-allocation: would exceed the filled quantity"),
        ApplyError::BadPart => err422("invalid split"),
        ApplyError::ShortStaging { .. } => err422("the block portfolio holds less than the split"),
        ApplyError::Db(e) => internal("failed to allocate", e),
    })?;
    tx.commit().await.map_err(|e| internal("commit", e))?;

    let to_portfolios: Vec<Uuid> = created.iter().map(|a| a.to_portfolio_id).collect();
    crate::event_bus::publish_transfer(state.event_bus(), block.portfolio_id, &to_portfolios, &block.instrument_id);
    let out = created
        .into_iter()
        .map(|c| Allocation {
            id: c.id,
            order_id,
            from_portfolio_id: block.portfolio_id,
            to_portfolio_id: c.to_portfolio_id,
            instrument_id: block.instrument_id.clone(),
            qty: c.qty,
            price: c.price,
            created_at: c.created_at,
        })
        .collect();
    Ok(Json(out))
}

/// List an order's allocations
#[utoipa::path(
    get, path = "/orders/{id}/allocations", tag = "orders",
    params(("id" = Uuid, Path, description = "Order ID")),
    responses((status = 200, description = "OK", body = [Allocation])),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn list_allocations(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id): Path<Uuid>,
) -> Result<Json<Vec<Allocation>>, ApiError> {
    require_order_grant(state.pool(), auth.principal_id, order_id, OrderAccess::View).await?;
    let rows = sqlx::query(
        "SELECT id, order_id, from_portfolio_id, to_portfolio_id, instrument_id, \
                qty::double precision AS qty, price::double precision AS price, created_at \
         FROM allocation WHERE order_id = $1 ORDER BY created_at",
    )
    .bind(order_id)
    .fetch_all(state.pool())
    .await
    .map_err(|err| internal("failed to load allocations", err))?;

    let allocs = rows
        .iter()
        .map(|r| Allocation {
            id: r.get("id"),
            order_id: r.get("order_id"),
            from_portfolio_id: r.get("from_portfolio_id"),
            to_portfolio_id: r.get("to_portfolio_id"),
            instrument_id: r.get("instrument_id"),
            qty: r.get("qty"),
            price: r.get("price"),
            created_at: r.get("created_at"),
        })
        .collect();
    Ok(Json(allocs))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReportQuery {
    /// `json` (default) or `csv`
    pub format: Option<String>,
}

/// An unknown order answers like an order the caller may not see.
async fn require_view(state: &AppState, auth: &AuthContext, order_id: Uuid) -> Result<(), ApiError> {
    let known: bool = query_scalar("SELECT EXISTS (SELECT 1 FROM order_state WHERE order_id = $1)")
        .bind(order_id)
        .fetch_one(state.pool())
        .await
        .map_err(|e| internal("failed to check order", e))?;
    if !known {
        return Err(forbidden());
    }
    require_order_grant(state.pool(), auth.principal_id, order_id, OrderAccess::View).await
}

/// Allocation report of a block order
#[utoipa::path(
    get, path = "/orders/{id}/allocation-report", tag = "orders",
    params(("id" = Uuid, Path, description = "Block order ID"), ReportQuery),
    responses(
        (status = 200, description = "The report: JSON, or `text/csv` with `?format=csv`", body = Report),
        (status = 400, description = "Unknown format"),
        (status = 403, description = "Unknown order, or no view access on the block"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn allocation_report(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id): Path<Uuid>,
    Query(q): Query<ReportQuery>,
) -> Result<Response, ApiError> {
    let csv = match q.format.as_deref() {
        None | Some("json") => false,
        Some("csv") => true,
        Some(_) => return Err(api_err(StatusCode::BAD_REQUEST, "format must be json or csv")),
    };
    require_view(&state, &auth, order_id).await?;
    // Child rows are shown only for portfolios the caller can view.
    let viewable = authz::visible_portfolios(state.pool(), auth.principal_id, Permission::PositionsView)
        .await
        .map_err(|e| internal("failed to load portfolios", e))?;
    let mut conn = state.pool().acquire().await.map_err(|e| internal("failed to get a connection", e))?;
    let report = report::build(&mut conn, order_id, &viewable)
        .await
        .map_err(|e| internal("failed to build report", e))?
        .ok_or_else(forbidden)?;
    if csv {
        let disposition = format!("attachment; filename=\"allocation-{order_id}.csv\"");
        let headers = [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ];
        Ok((headers, report::to_csv(&report)).into_response())
    } else {
        Ok(Json(report).into_response())
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BlocksQuery {
    /// 1 to 500, default 100
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BlockSummary {
    pub order_id: Uuid,
    pub symbol: String,
    pub side: String,
    pub status: String,
    pub filled_qty: f64,
    pub avg_px: Option<f64>,
    /// Child portfolios the caller can view
    pub children: i64,
}

/// Blocks the caller can view, newest first
#[utoipa::path(
    get, path = "/allocations", tag = "orders",
    params(BlocksQuery),
    responses((status = 200, description = "OK", body = [BlockSummary])),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn list_blocks(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<BlocksQuery>,
) -> Result<Json<Vec<BlockSummary>>, ApiError> {
    let fail = |e| internal("failed to list blocks", e);
    let pool = state.pool();
    let view_all = authz::visible_portfolios(pool, auth.principal_id, Permission::OrdersViewAll).await.map_err(fail)?;
    let view_own = authz::visible_portfolios(pool, auth.principal_id, Permission::OrdersViewOwn).await.map_err(fail)?;
    let viewable = authz::visible_portfolios(pool, auth.principal_id, Permission::PositionsView).await.map_err(fail)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    // A block has a plan or booked allocations. The order scope is the same as the order read.
    let rows = sqlx::query(
        "SELECT os.order_id, COALESCE(i.symbol, os.instrument_id) AS symbol, os.side, os.status, \
                os.cum_qty::float8 AS filled_qty, os.avg_px::float8 AS avg_px, \
                (SELECT count(*) FROM ( \
                     SELECT portfolio_id FROM allocation_plan_leg WHERE order_id = os.order_id \
                     UNION SELECT to_portfolio_id FROM allocation WHERE order_id = os.order_id) c \
                 WHERE c.portfolio_id = ANY($3)) AS children \
         FROM order_state os LEFT JOIN instrument i ON i.id::text = os.instrument_id \
         WHERE (os.portfolio_id = ANY($1) OR (os.portfolio_id = ANY($2) AND os.principal_id = $4)) \
           AND (EXISTS (SELECT 1 FROM allocation_plan p WHERE p.order_id = os.order_id) \
                OR EXISTS (SELECT 1 FROM allocation a WHERE a.order_id = os.order_id)) \
         ORDER BY os.created_at DESC, os.order_id LIMIT $5 OFFSET $6",
    )
    .bind(&view_all)
    .bind(&view_own)
    .bind(&viewable)
    .bind(auth.principal_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(fail)?;
    let out = rows
        .iter()
        .map(|r| BlockSummary {
            order_id: r.get("order_id"),
            symbol: r.get("symbol"),
            side: r.get("side"),
            status: r.get("status"),
            filled_qty: r.get("filled_qty"),
            avg_px: r.get("avg_px"),
            children: r.get("children"),
        })
        .collect();
    Ok(Json(out))
}
