//! Admin API for the currency list (`public.currency`): list, add, edit and
//! deactivate. Instruments foreign-key to a currency, so there is no delete —
//! an unused currency is deactivated instead. A pair whose quote currency is
//! missing is skipped at instrument-universe load ("unknown currency X"); adding
//! it here and loading again brings the pair in.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::admin::{map_db_error, AdminError};
use crate::app_state::AppState;

/// The routes, for the admin router (which adds the admin layer).
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/currencies", get(list_currencies).post(create_currency))
        .route("/admin/currencies/:code", put(update_currency))
}

/// A currency instruments can be priced in: ISO 4217 or a crypto quote asset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct Currency {
    /// Upper-case code, e.g. `USD`, `USDT`, `XRP`.
    pub code: String,
    pub name: String,
    /// ISO 4217 numeric code (3 digits); none for crypto assets.
    pub numeric_code: Option<String>,
    /// Decimal places prices and amounts are shown with.
    pub minor_units: Option<i32>,
    /// Inactive currencies stay for instruments already using them.
    pub is_active: bool,
}

/// Body of POST /admin/currencies.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct NewCurrency {
    pub code: String,
    pub name: String,
    pub numeric_code: Option<String>,
    pub minor_units: Option<i32>,
}

/// Body of PUT /admin/currencies/{code}. The code itself cannot change.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CurrencyUpdate {
    pub name: String,
    pub numeric_code: Option<String>,
    pub minor_units: Option<i32>,
    pub is_active: bool,
}

fn bad(msg: impl Into<String>) -> AdminError {
    AdminError::new(StatusCode::UNPROCESSABLE_ENTITY, msg)
}

/// Codes are what venues send: 1–12 upper-case letters or digits (e.g. `U`, `USD1`).
fn valid_code(code: &str) -> Result<String, AdminError> {
    let c = code.trim().to_ascii_uppercase();
    if c.is_empty() || c.len() > 12 || !c.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return Err(bad("code must be 1 to 12 letters or digits"));
    }
    Ok(c)
}

fn valid_fields(name: &str, numeric_code: &Option<String>, minor_units: Option<i32>) -> Result<(String, Option<String>), AdminError> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(bad("name is required"));
    }
    let numeric = numeric_code.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(n) = &numeric {
        if n.len() != 3 || !n.chars().all(|c| c.is_ascii_digit()) {
            return Err(bad("numeric code must be 3 digits"));
        }
    }
    if let Some(m) = minor_units {
        if !(0..=18).contains(&m) {
            return Err(bad("decimals must be between 0 and 18"));
        }
    }
    Ok((name, numeric))
}

async fn all(pool: &PgPool) -> Result<Vec<Currency>, sqlx::Error> {
    sqlx::query_as("SELECT code, name, numeric_code, minor_units, is_active FROM public.currency ORDER BY code")
        .fetch_all(pool)
        .await
}

/// List every currency, active or not
#[utoipa::path(
    get, path = "/admin/currencies", tag = "admin",
    responses((status = 200, description = "OK", body = [Currency])),
    security(("bearer_token" = []))
)]
pub async fn list_currencies(State(state): State<AppState>) -> Result<Json<Vec<Currency>>, AdminError> {
    Ok(Json(all(state.pool()).await.map_err(map_db_error)?))
}

/// Add a currency
///
/// Then load the venue's instrument universe again to bring in pairs that were
/// skipped as "unknown currency".
#[utoipa::path(
    post, path = "/admin/currencies", tag = "admin",
    request_body = NewCurrency,
    responses(
        (status = 201, description = "Created", body = Currency),
        (status = 409, description = "A currency with this code exists"),
        (status = 422, description = "Invalid field")
    ),
    security(("bearer_token" = []))
)]
pub async fn create_currency(
    State(state): State<AppState>,
    Json(body): Json<NewCurrency>,
) -> Result<(StatusCode, Json<Currency>), AdminError> {
    let code = valid_code(&body.code)?;
    let (name, numeric) = valid_fields(&body.name, &body.numeric_code, body.minor_units)?;
    let row: Currency = sqlx::query_as(
        "INSERT INTO public.currency (code, name, numeric_code, minor_units) VALUES ($1, $2, $3, $4) \
         RETURNING code, name, numeric_code, minor_units, is_active",
    )
    .bind(&code)
    .bind(&name)
    .bind(&numeric)
    .bind(body.minor_units)
    .fetch_one(state.pool())
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") => {
            AdminError::new(StatusCode::CONFLICT, format!("currency {code} already exists"))
        }
        _ => map_db_error(e),
    })?;
    Ok((StatusCode::CREATED, Json(row)))
}

/// Edit a currency, or deactivate it
#[utoipa::path(
    put, path = "/admin/currencies/{code}", tag = "admin",
    params(("code" = String, Path, description = "Currency code")),
    request_body = CurrencyUpdate,
    responses(
        (status = 200, description = "OK", body = Currency),
        (status = 404, description = "No such currency"),
        (status = 422, description = "Invalid field")
    ),
    security(("bearer_token" = []))
)]
pub async fn update_currency(
    State(state): State<AppState>,
    Path(code): Path<String>,
    Json(body): Json<CurrencyUpdate>,
) -> Result<Json<Currency>, AdminError> {
    let code = valid_code(&code)?;
    let (name, numeric) = valid_fields(&body.name, &body.numeric_code, body.minor_units)?;
    let row: Option<Currency> = sqlx::query_as(
        "UPDATE public.currency SET name = $2, numeric_code = $3, minor_units = $4, is_active = $5, updated_at = now() \
         WHERE code = $1 RETURNING code, name, numeric_code, minor_units, is_active",
    )
    .bind(&code)
    .bind(&name)
    .bind(&numeric)
    .bind(body.minor_units)
    .bind(body.is_active)
    .fetch_optional(state.pool())
    .await
    .map_err(map_db_error)?;
    row.map(Json).ok_or_else(|| AdminError::new(StatusCode::NOT_FOUND, format!("no currency {code}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_upper_cased_letters_or_digits() {
        assert_eq!(valid_code(" usd1 ").unwrap(), "USD1");
        assert_eq!(valid_code("U").unwrap(), "U");
        assert!(valid_code("").is_err());
        assert!(valid_code("US-D").is_err());
        assert!(valid_code("ABCDEFGHIJKLM").is_err(), "13 characters");
    }

    #[test]
    fn fields_are_checked() {
        assert_eq!(valid_fields(" Rand ", &Some("710".into()), Some(2)).unwrap(), ("Rand".into(), Some("710".into())));
        assert_eq!(valid_fields("XRP", &Some("  ".into()), Some(8)).unwrap().1, None, "blank numeric code is none");
        assert!(valid_fields(" ", &None, None).is_err(), "name required");
        assert!(valid_fields("X", &Some("71".into()), None).is_err(), "numeric code is 3 digits");
        assert!(valid_fields("X", &None, Some(19)).is_err(), "decimals capped");
    }

    async fn isolated_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("connect isolated test database")
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn the_migration_adds_binances_missing_quote_assets() {
        let pool = isolated_pool().await;
        let codes: Vec<String> = all(&pool).await.unwrap().into_iter().map(|c| c.code).collect();
        for c in ["AED", "ARS", "COP", "IDR", "KZT", "MXN", "THB", "ZAR", "EURI", "RLUSD", "SOL", "U", "USD1", "USDS", "XRP"] {
            assert!(codes.iter().any(|x| x == c), "{c} missing");
        }
        assert!(!codes.iter().any(|x| x == "456"), "456 is not a currency");
    }
}
