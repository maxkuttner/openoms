//! `GET /portfolios/{id}/statement` and `GET /portfolios/{id}/exports/{trades,fees}`.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use uuid::Uuid;

use super::build::{self, TOO_MANY_ROWS};
// Named in the OpenAPI attributes only: the spec takes the schema name from the last path segment.
#[allow(unused_imports)]
use super::build::{Fee, Statement, Trade};
use super::export::{self, RangeError, Section};
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::csv;
use crate::authz::{self, Permission};
use crate::handlers::{forbidden, internal, ApiError};

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StatementQuery {
    /// A finished UTC day, `YYYY-MM-DD`.
    pub date: Option<String>,
    /// `json` (default) or `csv`
    pub format: Option<String>,
    /// With `format=csv`: `summary`, `positions`, `trades` or `fees`
    pub section: Option<String>,
}

/// `json` (default) or `csv`: true for csv.
fn want_csv(format: Option<&str>) -> Result<bool, ApiError> {
    match format {
        None | Some("json") => Ok(false),
        Some("csv") => Ok(true),
        Some(_) => Err(api_err(StatusCode::BAD_REQUEST, "format must be json or csv")),
    }
}

fn parse_date(s: Option<&str>) -> Result<NaiveDate, ApiError> {
    s.and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .ok_or_else(|| api_err(StatusCode::BAD_REQUEST, "date must be YYYY-MM-DD"))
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
        (status = 200, description = "The statement, or one section as `text/csv` with `format=csv`", body = Statement),
        (status = 400, description = "Missing or bad date, bad format, or no section with format=csv"),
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
) -> Result<Response, ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;
    let csv_out = want_csv(q.format.as_deref())?;
    let date = parse_date(q.date.as_deref())?;
    let section = match (csv_out, q.section.as_deref()) {
        (false, _) => None,
        (true, s) => Some(
            s.and_then(Section::parse)
                .ok_or_else(|| api_err(StatusCode::BAD_REQUEST, "section must be summary, positions, trades or fees"))?,
        ),
    };
    let now = Utc::now();
    if date >= now.date_naive() {
        return Err(api_err(StatusCode::UNPROCESSABLE_ENTITY, "the day is not finished"));
    }
    match build::build(state.pool(), portfolio_id, date, now).await {
        Ok(Some(statement)) => match section {
            None => Ok(Json(statement).into_response()),
            Some(section) => {
                let e = csv::Export {
                    kind: &format!("statement_{}", section.name()),
                    portfolio_id: Some(portfolio_id),
                    from: Some(date),
                    to: Some(date),
                    rows: export::section_rows(&statement, section),
                };
                let name = format!("statement-{}-{date}-{}.csv", statement.portfolio_code, section.name());
                csv::download(state.pool(), &auth.principal_code, e, &name, export::statement_csv(&statement, section)).await
            }
        },
        Ok(None) => Err(forbidden()),
        Err(sqlx::Error::Protocol(m)) if m == TOO_MANY_ROWS => {
            Err(api_err(StatusCode::UNPROCESSABLE_ENTITY, "too many rows in that day"))
        }
        Err(e) => Err(internal("failed to build statement", e)),
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExportQuery {
    /// First UTC day, `YYYY-MM-DD`
    pub from: Option<String>,
    /// Last UTC day, included
    pub to: Option<String>,
    /// `json` (default) or `csv`
    pub format: Option<String>,
}

/// Checks authz, then the query. Returns the days and whether the answer is CSV.
async fn export_args(
    state: &AppState,
    auth: &AuthContext,
    portfolio_id: Uuid,
    q: &ExportQuery,
) -> Result<(NaiveDate, NaiveDate, bool), ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;
    let csv_out = want_csv(q.format.as_deref())?;
    let (from, to) = (parse_date(q.from.as_deref())?, parse_date(q.to.as_deref())?);
    if from > to || (to - from).num_days() >= export::MAX_RANGE_DAYS {
        return Err(api_err(StatusCode::BAD_REQUEST, "from must not be after to, and the range is 366 days at most"));
    }
    Ok((from, to, csv_out))
}

async fn export_range(
    state: &AppState,
    portfolio_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<export::Range, ApiError> {
    export::range(state.pool(), portfolio_id, from, to).await.map_err(|e| match e {
        RangeError::UnknownPortfolio => forbidden(),
        RangeError::TooMany => api_err(StatusCode::UNPROCESSABLE_ENTITY, "narrow the range"),
        RangeError::Db(e) => internal("failed to build the export", e),
    })
}

/// Trades of a portfolio over a range of days
///
/// The fills, allocation transfers and reported fills with a time in the range, one row each.
/// CSV adds one `TOTAL` row per currency and writes an audit row.
#[utoipa::path(
    get, path = "/portfolios/{id}/exports/trades", tag = "orders",
    params(("id" = Uuid, Path, description = "Portfolio ID"), ExportQuery),
    responses(
        (status = 200, description = "The trades, or `text/csv` with `format=csv`", body = [Trade]),
        (status = 400, description = "Missing or bad date, from after to, over 366 days, or bad format"),
        (status = 403, description = "No view grant for principal/portfolio, or unknown portfolio"),
        (status = 422, description = "More than 50000 rows: narrow the range"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn export_trades(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let (from, to, csv_out) = export_args(&state, &auth, portfolio_id, &q).await?;
    let r = export_range(&state, portfolio_id, from, to).await?;
    if !csv_out {
        return Ok(Json(r.trades).into_response());
    }
    let e = csv::Export { kind: "trades", portfolio_id: Some(portfolio_id), from: Some(from), to: Some(to), rows: r.trades.len() };
    let name = format!("trades-{}-{from}-{to}.csv", r.portfolio_code);
    csv::download(state.pool(), &auth.principal_code, e, &name, export::trades_csv(&r.portfolio_code, &r.trades)).await
}

/// Fees of a portfolio over a range of days
///
/// The fees with a time in the range, one row each.
/// CSV adds one `TOTAL` row per currency and writes an audit row.
#[utoipa::path(
    get, path = "/portfolios/{id}/exports/fees", tag = "orders",
    params(("id" = Uuid, Path, description = "Portfolio ID"), ExportQuery),
    responses(
        (status = 200, description = "The fees, or `text/csv` with `format=csv`", body = [Fee]),
        (status = 400, description = "Missing or bad date, from after to, over 366 days, or bad format"),
        (status = 403, description = "No view grant for principal/portfolio, or unknown portfolio"),
        (status = 422, description = "More than 50000 rows: narrow the range"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn export_fees(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let (from, to, csv_out) = export_args(&state, &auth, portfolio_id, &q).await?;
    let r = export_range(&state, portfolio_id, from, to).await?;
    if !csv_out {
        return Ok(Json(r.fees).into_response());
    }
    let e = csv::Export { kind: "fees", portfolio_id: Some(portfolio_id), from: Some(from), to: Some(to), rows: r.fees.len() };
    let name = format!("fees-{}-{from}-{to}.csv", r.portfolio_code);
    csv::download(state.pool(), &auth.principal_code, e, &name, export::fees_csv(&r.portfolio_code, &r.fees)).await
}
