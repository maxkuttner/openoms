//! TCA reads: one order, or a summary by strategy, portfolio or order.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use super::measure::{self, Row as TcaRow};
use super::store::{self, OrderTca, SELECT_TCA};
use crate::allocations::api::require_view;
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::csv;
use crate::handlers::{internal, ApiError};

/// The most rows one request reads. A longer result is refused, not cut.
const MAX_ROWS: i64 = 20_000;
const MAX_DAYS: i64 = 366;
const DEFAULT_DAYS: i64 = 30;

fn bad(message: &str) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.to_string() }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Pending {
    /// `pending` (not measured yet) or `not_measured` (never will be)
    pub status: String,
    pub reason: Option<String>,
}

/// TCA of one order
#[utoipa::path(
    get, path = "/orders/{id}/tca", tag = "orders",
    params(("id" = Uuid, Path, description = "Order ID")),
    responses(
        (status = 200, description = "The stored result, or `{\"status\":\"pending\"}` while it is not measured, or `not_measured` with a `reason` when it never will be", body = OrderTca),
        (status = 403, description = "Unknown order, or no view access on it"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_order_tca(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    require_view(&state, &auth, order_id).await?;
    match store::get(state.pool(), order_id).await.map_err(|e| internal("failed to load tca", e))? {
        Some(row) => Ok(Json(row).into_response()),
        None => {
            let reason = store::unmeasured_reason(state.pool(), order_id).await.map_err(|e| internal("failed to load tca", e))?;
            let (status, reason) = match reason {
                Some(r) => ("not_measured", Some(r.to_string())),
                None => ("pending", None),
            };
            Ok(Json(Pending { status: status.into(), reason }).into_response())
        }
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TcaQuery {
    /// UTC date of the last fill, default 30 days before `to`
    pub from: Option<NaiveDate>,
    /// UTC date of the last fill, included; default today
    pub to: Option<NaiveDate>,
    pub portfolio_id: Option<Uuid>,
    /// `strategy` (default), `portfolio` or `order`
    pub group: Option<String>,
    /// `json` (default) or `csv`
    pub format: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Group {
    Strategy,
    Portfolio,
    Order,
}

/// TCA summary of the orders the caller can view
#[utoipa::path(
    get, path = "/tca", tag = "orders",
    params(TcaQuery),
    responses(
        (status = 200, description = "Per group and currency (`group` strategy or portfolio), or the orders (`group=order`). JSON or `text/csv`", body = [TcaRow]),
        (status = 400, description = "Bad group, format or range, or more than 20000 orders"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_tca(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(q): Query<TcaQuery>,
) -> Result<Response, ApiError> {
    let group = match q.group.as_deref() {
        None | Some("strategy") => Group::Strategy,
        Some("portfolio") => Group::Portfolio,
        Some("order") => Group::Order,
        Some(_) => return Err(bad("group must be strategy, portfolio or order")),
    };
    let csv_out = match q.format.as_deref() {
        None | Some("json") => false,
        Some("csv") => true,
        Some(_) => return Err(bad("format must be json or csv")),
    };
    let to = q.to.unwrap_or_else(|| Utc::now().date_naive());
    let from = q.from.unwrap_or(to - Duration::days(DEFAULT_DAYS));
    if from > to || (to - from).num_days() >= MAX_DAYS {
        return Err(bad("the range must be 1 to 366 days"));
    }
    let start = from.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
    let end = (to + Duration::days(1)).and_hms_opt(0, 0, 0).expect("midnight").and_utc();

    let mut viewable = authz::visible_portfolios(state.pool(), auth.principal_id, Permission::PositionsView)
        .await
        .map_err(|e| internal("failed to load portfolios", e))?;
    if let Some(only) = q.portfolio_id {
        viewable.retain(|p| *p == only);
    }
    let pool = state.pool();
    let fail = |e| internal("failed to load tca", e);

    if group == Group::Order {
        let rows: Vec<OrderTca> = sqlx::query_as(&format!(
            "{SELECT_TCA} WHERE t.portfolio_id = ANY($1) AND t.vwap_to >= $2 AND t.vwap_to < $3 \
             ORDER BY t.vwap_to DESC, t.order_id LIMIT $4"
        ))
        .bind(&viewable)
        .bind(start)
        .bind(end)
        .bind(MAX_ROWS + 1)
        .fetch_all(pool)
        .await
        .map_err(fail)?;
        too_many(rows.len())?;
        if !csv_out {
            return Ok(Json(rows).into_response());
        }
        let e = csv::Export { kind: "tca_orders", portfolio_id: q.portfolio_id, from: Some(from), to: Some(to), rows: rows.len() };
        return csv::download(pool, &auth.principal_code, e, "tca-orders.csv", orders_csv(&rows)).await;
    }

    let key = if group == Group::Strategy { "s.code".to_string() } else { "p.code".to_string() };
    let rows = sqlx::query(&format!(
        "SELECT {key} AS grp, t.currency, t.notional::float8 AS notional, t.slippage_arrival_bps, t.slippage_vwap_bps \
           FROM order_tca t JOIN portfolio p ON p.id = t.portfolio_id LEFT JOIN strategy s ON s.portfolio_id = t.portfolio_id \
          WHERE t.portfolio_id = ANY($1) AND t.vwap_to >= $2 AND t.vwap_to < $3 LIMIT $4"
    ))
    .bind(&viewable)
    .bind(start)
    .bind(end)
    .bind(MAX_ROWS + 1)
    .fetch_all(pool)
    .await
    .map_err(fail)?;
    too_many(rows.len())?;
    let input: Vec<_> = rows
        .iter()
        .map(|r| (r.get("grp"), r.get("currency"), r.get("notional"), r.get("slippage_arrival_bps"), r.get("slippage_vwap_bps")))
        .collect();
    let summary = measure::aggregate(&input);
    if !csv_out {
        return Ok(Json(summary).into_response());
    }
    let kind = if group == Group::Strategy { "tca_strategy" } else { "tca_portfolio" };
    let e = csv::Export { kind, portfolio_id: q.portfolio_id, from: Some(from), to: Some(to), rows: summary.len() };
    csv::download(pool, &auth.principal_code, e, "tca-summary.csv", summary_csv(&summary)).await
}

fn too_many(n: usize) -> Result<(), ApiError> {
    if n as i64 > MAX_ROWS {
        return Err(bad("more than 20000 orders in the range; use a shorter range or one portfolio"));
    }
    Ok(())
}

fn opt(x: Option<f64>) -> String {
    x.map(csv::num).unwrap_or_default()
}

fn summary_csv(rows: &[TcaRow]) -> String {
    let head = ["group", "currency", "orders", "measured_arrival", "measured_vwap", "arrival_bps", "vwap_bps"];
    let mut out = csv::line(&head.map(String::from));
    for r in rows {
        out += &csv::line(&[
            csv::text(r.group.as_deref().unwrap_or("")),
            csv::text(&r.currency),
            r.orders.to_string(),
            r.measured_arrival.to_string(),
            r.measured_vwap.to_string(),
            opt(r.arrival_bps),
            opt(r.vwap_bps),
        ]);
    }
    out
}

fn orders_csv(rows: &[OrderTca]) -> String {
    let head = [
        "order_id", "portfolio", "strategy", "symbol", "side", "qty", "avg_px", "notional", "currency", "arrival_px", "vwap_px",
        "slippage_arrival_bps", "slippage_vwap_bps", "arrival_reason", "vwap_reason", "last_fill_at",
    ];
    let mut out = csv::line(&head.map(String::from));
    for r in rows {
        out += &csv::line(&[
            r.order_id.to_string(),
            csv::text(&r.portfolio_code),
            csv::text(r.strategy_code.as_deref().unwrap_or("")),
            csv::text(&r.symbol),
            csv::text(&r.side),
            csv::num(r.filled_qty),
            csv::num(r.avg_px),
            csv::num(r.notional),
            csv::text(&r.currency),
            opt(r.arrival_px),
            opt(r.vwap_px),
            opt(r.slippage_arrival_bps),
            opt(r.slippage_vwap_bps),
            csv::text(r.arrival_reason.as_deref().unwrap_or("")),
            csv::text(r.vwap_reason.as_deref().unwrap_or("")),
            r.vwap_to.to_rfc3339(),
        ]);
    }
    out
}
