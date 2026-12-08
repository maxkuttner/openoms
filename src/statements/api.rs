//! `GET /portfolios/{id}/statement`.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    Json,
};
use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use uuid::Uuid;

use super::build::{self, Statement, TOO_MANY_ROWS};
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::handlers::{forbidden, internal, ApiError};

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StatementQuery {
    /// A finished UTC day, `YYYY-MM-DD`.
    pub date: Option<String>,
}

fn api_err(status: StatusCode, message: &str) -> ApiError {
    ApiError { status, message: message.to_string() }
}

/// Daily statement of a portfolio
///
/// Trades, fees, opening and closing positions and P&L for one finished UTC day.
/// It is computed on demand from the position inputs and stored daily closes, so a late fill
/// changes the day when it is read again. A line without a stored close has no value and says why.
#[utoipa::path(
    get, path = "/portfolios/{id}/statement", tag = "orders",
    params(("id" = Uuid, Path, description = "Portfolio ID"), StatementQuery),
    responses(
        (status = 200, description = "OK", body = Statement),
        (status = 400, description = "Missing or bad date"),
        (status = 403, description = "No view grant for principal/portfolio, or unknown portfolio"),
        (status = 422, description = "The day is not finished, or it has too many rows"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_statement(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
    Query(q): Query<StatementQuery>,
) -> Result<Json<Statement>, ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;
    let date = q
        .date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .ok_or_else(|| api_err(StatusCode::BAD_REQUEST, "date must be YYYY-MM-DD"))?;
    let now = Utc::now();
    if date >= now.date_naive() {
        return Err(api_err(StatusCode::UNPROCESSABLE_ENTITY, "the day is not finished"));
    }
    match build::build(state.pool(), portfolio_id, date, now).await {
        Ok(Some(statement)) => Ok(Json(statement)),
        Ok(None) => Err(forbidden()),
        Err(sqlx::Error::Protocol(m)) if m == TOO_MANY_ROWS => {
            Err(api_err(StatusCode::UNPROCESSABLE_ENTITY, "too many rows in that day"))
        }
        Err(e) => Err(internal("failed to build statement", e)),
    }
}
