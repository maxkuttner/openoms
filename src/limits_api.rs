//! PM-managed risk limits in the trader API: the same `risk_limits` rows and
//! validation as `/admin/risk-limits`, scoped to the caller's portfolios.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::admin::{
    validate_trading_state, RiskLimit, UpdateRiskLimit, RISK_LIMIT_SELECT,
};
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::handlers::{internal, ApiError};
use crate::risk_kill::{self, Actor};
use crate::risk_watch;

/// Every limit row of one portfolio.
pub async fn list_limits(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
) -> Result<Json<Vec<RiskLimit>>, ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::LimitsView, portfolio_id).await?;
    let sql = format!(
        "SELECT {RISK_LIMIT_SELECT} FROM risk_limits WHERE portfolio_id = $1 ORDER BY instrument_id"
    );
    let rows = sqlx::query_as::<_, RiskLimit>(&sql)
        .bind(portfolio_id)
        .fetch_all(state.pool())
        .await
        .map_err(|e| internal("failed to load limits", e))?;
    Ok(Json(rows))
}

/// Create or update the limit for one instrument. Body and semantics follow the
/// admin PATCH: omitted fields keep their value (a new row starts ACTIVE).
pub async fn put_limit(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((portfolio_id, instrument_id)): Path<(Uuid, String)>,
    Json(payload): Json<UpdateRiskLimit>,
) -> Result<Json<RiskLimit>, ApiError> {
    crate::authz::require_mfa(&auth)?;
    authz::require(state.pool(), auth.principal_id, Permission::LimitsManage, portfolio_id).await?;
    if let Some(ts) = payload.trading_state.as_deref() {
        validate_trading_state(ts)?;
    }
    let ctx = "failed to save limit";
    let mut tx = state.pool().begin().await.map_err(|e| internal(ctx, e))?;
    let before = sqlx::query_as::<_, RiskLimit>(&format!(
        "SELECT {RISK_LIMIT_SELECT} FROM risk_limits WHERE portfolio_id = $1 AND instrument_id = $2 FOR UPDATE"
    ))
    .bind(portfolio_id)
    .bind(&instrument_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| internal(ctx, e))?;
    let after = sqlx::query_as::<_, RiskLimit>(&format!(
        "INSERT INTO risk_limits \
           (portfolio_id, instrument_id, trading_state, max_order_quantity, \
            max_order_notional, max_position_quantity, max_position_notional) \
         VALUES ($1, $2, COALESCE($3, 'ACTIVE'), $4, $5, $6, $7) \
         ON CONFLICT (portfolio_id, instrument_id) DO UPDATE SET \
            trading_state         = COALESCE($3, risk_limits.trading_state), \
            max_order_quantity    = COALESCE($4, risk_limits.max_order_quantity), \
            max_order_notional    = COALESCE($5, risk_limits.max_order_notional), \
            max_position_quantity = COALESCE($6, risk_limits.max_position_quantity), \
            max_position_notional = COALESCE($7, risk_limits.max_position_notional), \
            updated_at = now() \
         RETURNING {RISK_LIMIT_SELECT}"
    ))
    .bind(portfolio_id)
    .bind(&instrument_id)
    .bind(payload.trading_state)
    .bind(payload.max_order_quantity)
    .bind(payload.max_order_notional)
    .bind(payload.max_position_quantity)
    .bind(payload.max_position_notional)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        // CHECK constraint: a non-positive maximum.
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23514") => ApiError {
            status: StatusCode::BAD_REQUEST,
            message: "limits must be greater than zero".to_string(),
        },
        _ => internal(ctx, e),
    })?;
    let detail = serde_json::json!({
        "portfolio_id": portfolio_id,
        "instrument_id": instrument_id,
        "before": before,
        "after": after,
    });
    sqlx::query("INSERT INTO audit_event (actor, action, target_principal_id, detail) VALUES ($1, 'limits.changed', NULL, $2)")
        .bind(&auth.principal_code)
        .bind(detail)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    tx.commit().await.map_err(|e| internal(ctx, e))?;
    Ok(Json(after))
}

/// A portfolio's account-wide limits and trading state. Money limits are in
/// the portfolio base currency; null means not set.
#[derive(Debug, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct PortfolioLimits {
    pub portfolio_id: Uuid,
    pub code: String,
    pub max_daily_loss: Option<f64>,
    pub max_gross_exposure: Option<f64>,
    pub max_net_exposure: Option<f64>,
    pub max_open_orders: Option<i32>,
    pub breach_action: String,
    pub trading_state: String,
    pub state_scope: Option<String>,
}

/// Omitted fields keep their value; `null` clears a limit. `trading_state`
/// may tighten the state (scope pm) or lift it to ACTIVE when the caller may
/// resume.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutPortfolioLimits {
    #[serde(default, deserialize_with = "nullable")]
    #[schema(value_type = Option<f64>)]
    pub max_daily_loss: Option<Option<f64>>,
    #[serde(default, deserialize_with = "nullable")]
    #[schema(value_type = Option<f64>)]
    pub max_gross_exposure: Option<Option<f64>>,
    #[serde(default, deserialize_with = "nullable")]
    #[schema(value_type = Option<f64>)]
    pub max_net_exposure: Option<Option<f64>>,
    #[serde(default, deserialize_with = "nullable")]
    #[schema(value_type = Option<i32>)]
    pub max_open_orders: Option<Option<i32>>,
    pub breach_action: Option<String>,
    pub trading_state: Option<String>,
}

/// Tell a missing field (None) from an explicit null (Some(None)).
pub(crate) fn nullable<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

const PORTFOLIO_LIMITS_SELECT: &str = "SELECT p.id AS portfolio_id, p.code, \
        l.max_daily_loss::float8 AS max_daily_loss, \
        l.max_gross_exposure::float8 AS max_gross_exposure, \
        l.max_net_exposure::float8 AS max_net_exposure, \
        l.max_open_orders, COALESCE(l.breach_action, 'REDUCING') AS breach_action, \
        p.trading_state, p.state_scope \
     FROM portfolio p LEFT JOIN portfolio_limit l ON l.portfolio_id = p.id";

fn bad_request(message: &str) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.to_string() }
}

/// A limit must be a finite number above zero.
fn check_money(name: &str, value: Option<f64>) -> Result<(), ApiError> {
    match value {
        Some(v) if !v.is_finite() || v <= 0.0 => Err(bad_request(&format!("{name} must be greater than zero"))),
        _ => Ok(()),
    }
}

/// The portfolios the caller may view limits of, with their account limits.
#[utoipa::path(
    get, path = "/admin/portfolio-limits", tag = "risk",
    responses((status = 200, description = "Limits per portfolio", body = Vec<PortfolioLimits>)),
    security(("bearer_token" = []))
)]
pub async fn list_portfolio_limits(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Result<Json<Vec<PortfolioLimits>>, ApiError> {
    authz::require_grant(state.pool(), &auth, crate::access_grants::GrantKey::LimitsView).await?;
    let visible = authz::visible_portfolios(state.pool(), auth.principal_id, Permission::LimitsView)
        .await
        .map_err(|e| internal("failed to load limits", e))?;
    let rows = sqlx::query_as::<_, PortfolioLimits>(&format!("{PORTFOLIO_LIMITS_SELECT} WHERE p.id = ANY($1) ORDER BY p.code"))
        .bind(visible)
        .fetch_all(state.pool())
        .await
        .map_err(|e| internal("failed to load limits", e))?;
    Ok(Json(rows))
}

/// Set a portfolio's account limits, breach action and trading state. Audited.
#[utoipa::path(
    put, path = "/admin/portfolio-limits/{portfolio_id}", tag = "risk",
    params(("portfolio_id" = Uuid, Path, description = "Portfolio id")),
    request_body = PutPortfolioLimits,
    responses(
        (status = 200, description = "Saved", body = PortfolioLimits),
        (status = 400, description = "Bad limit, action or state"),
        (status = 403, description = "Not allowed"),
    ),
    security(("bearer_token" = []))
)]
pub async fn put_portfolio_limit(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
    Json(body): Json<PutPortfolioLimits>,
) -> Result<Json<PortfolioLimits>, ApiError> {
    authz::require_mfa(&auth)?;
    authz::require(state.pool(), auth.principal_id, Permission::LimitsManage, portfolio_id).await?;
    check_money("max_daily_loss", body.max_daily_loss.flatten())?;
    check_money("max_gross_exposure", body.max_gross_exposure.flatten())?;
    check_money("max_net_exposure", body.max_net_exposure.flatten())?;
    if body.max_open_orders.flatten().is_some_and(|n| n <= 0) {
        return Err(bad_request("max_open_orders must be greater than zero"));
    }
    if let Some(action) = body.breach_action.as_deref() {
        if !matches!(action, "REDUCING" | "HALTED") {
            return Err(bad_request("breach_action must be REDUCING or HALTED"));
        }
    }
    let target = body.trading_state.as_deref().map(crate::portfolio_risk::parse_state).transpose()
        .map_err(|_| bad_request("trading_state must be ACTIVE, REDUCING, or HALTED"))?;

    let ctx = "failed to save limits";
    let select = format!("{PORTFOLIO_LIMITS_SELECT} WHERE p.id = $1");
    let is_admin = crate::admin_bootstrap::is_active_admin(state.pool(), auth.principal_id)
        .await
        .map_err(|e| internal(ctx, e))?;
    let actor = Actor { principal_id: auth.principal_id, is_admin };
    // The price load is slow: read it before the lock. Only a lift needs it.
    let breached = if target == Some(risk::TradingState::Active) {
        risk_watch::breached_now(&state, portfolio_id).await.map_err(|e| internal(ctx, e))?
    } else {
        false
    };

    // Limits and state change in one transaction: a refused step saves nothing.
    let mut tx = state.pool().begin().await.map_err(|e| internal(ctx, e))?;
    let (current, _) = risk_kill::lock_state(&mut tx, portfolio_id).await.map_err(|e| internal(ctx, e))?;
    if let Some(target) = target {
        // HALTED to REDUCING is a lift too: it goes through a resume first.
        if target != current && target != current.strictest(target) && target != risk::TradingState::Active {
            return Err(bad_request("resume first, then set REDUCING"));
        }
    }
    let before = sqlx::query_as::<_, PortfolioLimits>(&select)
        .bind(portfolio_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    sqlx::query(
        "INSERT INTO portfolio_limit (portfolio_id, max_daily_loss, max_gross_exposure, max_net_exposure, max_open_orders, breach_action) \
         VALUES ($1, $2, $3, $4, $5, COALESCE($6, 'REDUCING')) \
         ON CONFLICT (portfolio_id) DO UPDATE SET \
            max_daily_loss     = CASE WHEN $7  THEN $2 ELSE portfolio_limit.max_daily_loss END, \
            max_gross_exposure = CASE WHEN $8  THEN $3 ELSE portfolio_limit.max_gross_exposure END, \
            max_net_exposure   = CASE WHEN $9  THEN $4 ELSE portfolio_limit.max_net_exposure END, \
            max_open_orders    = CASE WHEN $10 THEN $5 ELSE portfolio_limit.max_open_orders END, \
            breach_action      = COALESCE($6, portfolio_limit.breach_action), \
            updated_at = now()",
    )
    .bind(portfolio_id)
    .bind(body.max_daily_loss.flatten())
    .bind(body.max_gross_exposure.flatten())
    .bind(body.max_net_exposure.flatten())
    .bind(body.max_open_orders.flatten())
    .bind(&body.breach_action)
    .bind(body.max_daily_loss.is_some())
    .bind(body.max_gross_exposure.is_some())
    .bind(body.max_net_exposure.is_some())
    .bind(body.max_open_orders.is_some())
    .execute(&mut *tx)
    .await
    .map_err(|e| internal(ctx, e))?;
    if let Some(target) = target {
        if target == risk::TradingState::Active {
            risk_kill::resume_in(&mut tx, &actor, portfolio_id, breached).await?;
        } else {
            risk_kill::tighten_in(&mut tx, &actor, portfolio_id, target, "limits change").await?;
        }
    }
    let after = sqlx::query_as::<_, PortfolioLimits>(&select)
        .bind(portfolio_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    let detail = serde_json::json!({
        "portfolio_id": portfolio_id,
        "before": before,
        "after": after,
        "trading_state": body.trading_state,
    });
    sqlx::query("INSERT INTO audit_event (actor, action, target_principal_id, detail) VALUES ($1, 'portfolio_limits.changed', NULL, $2)")
        .bind(&auth.principal_code)
        .bind(detail)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    tx.commit().await.map_err(|e| internal(ctx, e))?;
    Ok(Json(after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::tests::{test_app_state, test_pool};
    use sqlx::PgPool;

    async fn user(pool: &PgPool, role: &str) -> AuthContext {
        let id = Uuid::new_v4();
        let code = format!("limits-{role}-{id}");
        sqlx::query("INSERT INTO principal (id, code, principal_type, display_name, status) VALUES ($1, $2, 'HUMAN', $2, 'ACTIVE')")
            .bind(id).bind(&code).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO principal_role (principal_id, role_code) VALUES ($1, $2)")
            .bind(id).bind(role).execute(pool).await.unwrap();
        if role == "pm" {
            // limits_set is not a default grant: an admin grants it.
            crate::access_grants::grant_via_group(pool, id, &[crate::access_grants::GrantKey::LimitsSet]).await;
        }
        AuthContext::machine(id, code)
    }

    async fn portfolio(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
            .bind(id).bind(format!("limits-{id}")).execute(pool).await.unwrap();
        id
    }

    async fn grant(pool: &PgPool, who: &AuthContext, portfolio: Uuid) {
        sqlx::query("INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_trade, can_view) VALUES ($1, $2, $3, true, true)")
            .bind(Uuid::new_v4()).bind(who.principal_id).bind(portfolio).execute(pool).await.unwrap();
    }

    fn body(max_order_quantity: f64) -> UpdateRiskLimit {
        UpdateRiskLimit {
            trading_state: None,
            max_order_quantity: Some(max_order_quantity),
            max_order_notional: None,
            max_position_quantity: None,
            max_position_notional: None,
        }
    }

    async fn put(pool: &PgPool, who: &AuthContext, p: Uuid, i: &str, b: UpdateRiskLimit) -> Result<Json<RiskLimit>, ApiError> {
        put_limit(State(test_app_state(pool.clone())), Extension(who.clone()), Path((p, i.to_string())), Json(b)).await
    }

    async fn list(pool: &PgPool, who: &AuthContext, p: Uuid) -> Result<Json<Vec<RiskLimit>>, ApiError> {
        list_limits(State(test_app_state(pool.clone())), Extension(who.clone()), Path(p)).await
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn trader_can_view_limits() {
        let pool = test_pool().await;
        let (pm, trader) = (user(&pool, "pm").await, user(&pool, "trader").await);
        let p = portfolio(&pool).await;
        grant(&pool, &pm, p).await;
        grant(&pool, &trader, p).await;
        let _ = put(&pool, &pm, p, "BTC", body(5.0)).await.unwrap();
        let rows = list(&pool, &trader, p).await.unwrap().0;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].instrument_id, "BTC");
        assert_eq!(rows[0].max_order_quantity, Some(5.0));
        assert_eq!(rows[0].trading_state, "ACTIVE");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn trader_cannot_change_limits() {
        let pool = test_pool().await;
        let trader = user(&pool, "trader").await;
        let p = portfolio(&pool).await;
        grant(&pool, &trader, p).await;
        let err = put(&pool, &trader, p, "BTC", body(5.0)).await.unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM risk_limits WHERE portfolio_id = $1")
            .bind(p).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn pm_change_is_audited_with_before_after() {
        let pool = test_pool().await;
        let pm = user(&pool, "pm").await;
        let p = portfolio(&pool).await;
        grant(&pool, &pm, p).await;
        let _ = put(&pool, &pm, p, "ETH", body(5.0)).await.unwrap();
        let after = put(&pool, &pm, p, "ETH", body(9.0)).await.unwrap().0;
        assert_eq!(after.max_order_quantity, Some(9.0));
        let details: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT detail FROM audit_event WHERE action = 'limits.changed' AND actor = $1 \
             AND target_principal_id IS NULL ORDER BY id",
        )
        .bind(&pm.principal_code).fetch_all(&pool).await.unwrap();
        assert_eq!(details.len(), 2);
        assert!(details[0]["before"].is_null());
        assert_eq!(details[1]["before"]["max_order_quantity"], 5.0);
        assert_eq!(details[1]["after"]["max_order_quantity"], 9.0);
        assert_eq!(details[1]["instrument_id"], "ETH");
        assert_eq!(details[1]["portfolio_id"], p.to_string());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn idor_limits_outside_scope_is_403() {
        let pool = test_pool().await;
        let pm = user(&pool, "pm").await;
        let (mine, other) = (portfolio(&pool).await, portfolio(&pool).await);
        grant(&pool, &pm, mine).await;
        assert_eq!(list(&pool, &pm, other).await.unwrap_err().status, StatusCode::FORBIDDEN);
        assert_eq!(put(&pool, &pm, other, "BTC", body(1.0)).await.unwrap_err().status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn invalid_bodies_are_400() {
        let pool = test_pool().await;
        let pm = user(&pool, "pm").await;
        let p = portfolio(&pool).await;
        grant(&pool, &pm, p).await;
        let mut b = body(1.0);
        b.trading_state = Some("BOGUS".into());
        assert_eq!(put(&pool, &pm, p, "BTC", b).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        assert_eq!(put(&pool, &pm, p, "BTC", body(-1.0)).await.unwrap_err().status, StatusCode::BAD_REQUEST);
    }

    fn limits_body(loss: Option<f64>) -> PutPortfolioLimits {
        PutPortfolioLimits {
            max_daily_loss: loss.map(Some),
            max_gross_exposure: None,
            max_net_exposure: None,
            max_open_orders: None,
            breach_action: None,
            trading_state: None,
        }
    }

    async fn put_pf(pool: &PgPool, who: &AuthContext, p: Uuid, b: PutPortfolioLimits) -> Result<Json<PortfolioLimits>, ApiError> {
        put_portfolio_limit(State(crate::strategies::test_support::state(pool.clone())), Extension(who.clone()), Path(p), Json(b)).await
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn portfolio_limit_put_is_audited_and_needs_limits_set() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let p = portfolio(&pool).await;
        // A pm without the limits_set grant.
        let id = Uuid::new_v4();
        let code = format!("limits-nogrant-{id}");
        sqlx::query("INSERT INTO principal (id, code, principal_type, display_name, status) VALUES ($1, $2, 'HUMAN', $2, 'ACTIVE')")
            .bind(id).bind(&code).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO principal_role (principal_id, role_code) VALUES ($1, 'pm')").bind(id).execute(&pool).await.unwrap();
        let plain = AuthContext::machine(id, code);
        grant(&pool, &plain, p).await;
        assert_eq!(put_pf(&pool, &plain, p, limits_body(Some(100.0))).await.unwrap_err().status, StatusCode::FORBIDDEN);

        let pm = user(&pool, "pm").await;
        grant(&pool, &pm, p).await;
        let _ = put_pf(&pool, &pm, p, limits_body(Some(100.0))).await.unwrap();
        let mut b = limits_body(Some(250.0));
        b.breach_action = Some("HALTED".into());
        let after = put_pf(&pool, &pm, p, b).await.unwrap().0;
        assert_eq!((after.max_daily_loss, after.breach_action.as_str()), (Some(250.0), "HALTED"));
        let details: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT detail FROM audit_event WHERE action = 'portfolio_limits.changed' AND actor = $1 ORDER BY id",
        )
        .bind(&pm.principal_code).fetch_all(&pool).await.unwrap();
        assert_eq!(details.len(), 2);
        assert_eq!(details[1]["before"]["max_daily_loss"], 100.0);
        assert_eq!(details[1]["after"]["max_daily_loss"], 250.0);
        let listed = list_portfolio_limits(State(crate::strategies::test_support::state(pool.clone())), Extension(pm)).await.unwrap().0;
        assert!(listed.iter().any(|r| r.portfolio_id == p && r.max_daily_loss == Some(250.0)));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn negative_limit_is_400() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let pm = user(&pool, "pm").await;
        let p = portfolio(&pool).await;
        grant(&pool, &pm, p).await;
        assert_eq!(put_pf(&pool, &pm, p, limits_body(Some(-1.0))).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        assert_eq!(put_pf(&pool, &pm, p, limits_body(Some(0.0))).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        let mut b = limits_body(None);
        b.max_open_orders = Some(Some(-3));
        assert_eq!(put_pf(&pool, &pm, p, b).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        let mut b = limits_body(None);
        b.breach_action = Some("NOPE".into());
        assert_eq!(put_pf(&pool, &pm, p, b).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        let mut b = limits_body(None);
        b.trading_state = Some("NOPE".into());
        assert_eq!(put_pf(&pool, &pm, p, b).await.unwrap_err().status, StatusCode::BAD_REQUEST);
    }

    async fn column(pool: &PgPool, p: Uuid) -> Option<f64> {
        sqlx::query_scalar("SELECT max_daily_loss::float8 FROM portfolio_limit WHERE portfolio_id = $1")
            .bind(p).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn null_clears_a_limit_and_omitted_keeps_it() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let pm = user(&pool, "pm").await;
        let p = portfolio(&pool).await;
        grant(&pool, &pm, p).await;
        let _ = put_pf(&pool, &pm, p, limits_body(Some(100.0))).await.unwrap();
        let mut keep: PutPortfolioLimits = serde_json::from_str(r#"{"max_open_orders": 7}"#).unwrap();
        keep.breach_action = None;
        let _ = put_pf(&pool, &pm, p, keep).await.unwrap();
        assert_eq!(column(&pool, p).await, Some(100.0));
        let clear: PutPortfolioLimits = serde_json::from_str(r#"{"max_daily_loss": null}"#).unwrap();
        let after = put_pf(&pool, &pm, p, clear).await.unwrap().0;
        assert_eq!((column(&pool, p).await, after.max_open_orders), (None, Some(7)));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn state_through_put_is_logged_and_refused_steps_save_nothing() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let pm = user(&pool, "pm").await;
        let p = portfolio(&pool).await;
        grant(&pool, &pm, p).await;
        let mut b = limits_body(Some(5.0));
        b.trading_state = Some("HALTED".into());
        let after = put_pf(&pool, &pm, p, b).await.unwrap().0;
        assert_eq!((after.trading_state.as_str(), after.state_scope.as_deref()), ("HALTED", Some("pm")));
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM risk_event WHERE portfolio_id = $1 AND actor_principal_id = $2 AND action = 'kill'")
            .bind(p).bind(pm.principal_id).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1);
        // HALTED to REDUCING is refused; the new limit is not saved.
        let mut b = limits_body(Some(9.0));
        b.trading_state = Some("REDUCING".into());
        let e = put_pf(&pool, &pm, p, b).await.unwrap_err();
        assert_eq!((e.status, e.message.contains("resume first")), (StatusCode::BAD_REQUEST, true));
        assert_eq!(column(&pool, p).await, Some(5.0));
        // A lift the caller may not do is refused as a whole.
        sqlx::query("UPDATE portfolio SET state_scope = 'admin' WHERE id = $1").bind(p).execute(&pool).await.unwrap();
        let mut b = limits_body(Some(9.0));
        b.trading_state = Some("ACTIVE".into());
        assert_eq!(put_pf(&pool, &pm, p, b).await.unwrap_err().status, StatusCode::FORBIDDEN);
        assert_eq!(column(&pool, p).await, Some(5.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn other_portfolio_and_trader_state_change_are_403() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let (pm, trader) = (user(&pool, "pm").await, user(&pool, "trader").await);
        let (mine, other) = (portfolio(&pool).await, portfolio(&pool).await);
        grant(&pool, &pm, mine).await;
        grant(&pool, &trader, mine).await;
        assert_eq!(put_pf(&pool, &pm, other, limits_body(Some(1.0))).await.unwrap_err().status, StatusCode::FORBIDDEN);
        let mut b = limits_body(None);
        b.trading_state = Some("HALTED".into());
        assert_eq!(put_pf(&pool, &trader, mine, b).await.unwrap_err().status, StatusCode::FORBIDDEN);
        let st: String = sqlx::query_scalar("SELECT trading_state FROM portfolio WHERE id = $1").bind(mine).fetch_one(&pool).await.unwrap();
        assert_eq!(st, "ACTIVE");
    }
}
