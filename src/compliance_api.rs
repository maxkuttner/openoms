//! Admin routes for the compliance settings (restricted list, portfolio rules,
//! approval threshold) and the approver routes. The approver routes only call
//! `approvals`; the decision logic lives there.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::approvals::{self, ApprovalOutcome, PendingOrder};
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::handlers::{forbidden, internal, ApiError};

const INSTRUMENT_CLASSES: [&str; 9] = ["SPOT", "FUTURE", "FORWARD", "OPTION", "SWAP", "PERPETUAL", "CFD", "BOND", "WARRANT"];
const ASSET_CLASSES: [&str; 7] = ["EQUITY", "FX", "COMMODITY", "DEBT", "INDEX", "CRYPTO", "ALTERNATIVE"];
/// The approval timeout may be one minute up to one week.
const MAX_EXPIRY_MINUTES: i32 = 7 * 24 * 60;
const DEFAULT_EXPIRY_MINUTES: i32 = 1440;

/// The admin routes. The caller adds the admin middleware.
pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/admin/restricted-instruments", get(list_restricted))
        .route("/admin/restricted-instruments/:instrument_id", put(put_restricted).delete(delete_restricted))
        .route("/admin/portfolios/:id/compliance", get(get_portfolio).put(put_portfolio))
}

/// The approver routes. The caller adds the session middleware.
pub fn approver_routes() -> Router<AppState> {
    Router::new()
        .route("/approvals", get(list_approvals))
        .route("/approvals/:order_id/approve", post(approve))
        .route("/approvals/:order_id/reject", post(reject))
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.into() }
}

fn unprocessable(message: &str) -> ApiError {
    ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: message.to_string() }
}

/// One risk log row for a settings change. `detail` holds before and after.
async fn log_edit(
    tx: &mut PgConnection,
    auth: &AuthContext,
    scope: &str,
    portfolio_id: Option<Uuid>,
    detail: serde_json::Value,
) -> Result<(), ApiError> {
    sqlx::query("INSERT INTO risk_event (actor_principal_id, action, scope, portfolio_id, detail) VALUES ($1, 'compliance_edit', $2, $3, $4)")
        .bind(auth.principal_id)
        .bind(scope)
        .bind(portfolio_id)
        .bind(detail.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| internal("failed to write the risk event", e))?;
    Ok(())
}

// ---- restricted list ----

#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct Restricted {
    pub instrument_id: i64,
    /// Display symbol of the instrument.
    pub symbol: String,
    pub name: String,
    /// BLOCK or ALLOW_GROUPS.
    pub mode: String,
    pub reason: Option<String>,
    /// Groups that may still open the instrument (ALLOW_GROUPS only).
    pub group_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Copy, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RestrictedMode {
    Block,
    AllowGroups,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutRestricted {
    pub mode: RestrictedMode,
    pub reason: Option<String>,
    #[serde(default)]
    pub group_ids: Vec<Uuid>,
}

const RESTRICTED_SELECT: &str = "SELECT r.instrument_id, COALESCE(i.symbol, '') AS symbol, COALESCE(i.name, '') AS name, r.mode, r.reason, \
        COALESCE(array_agg(g.group_id ORDER BY g.group_id) FILTER (WHERE g.group_id IS NOT NULL), '{}') AS group_ids \
     FROM restricted_instrument r LEFT JOIN instrument i ON i.id = r.instrument_id \
     LEFT JOIN restricted_instrument_group g ON g.instrument_id = r.instrument_id";

async fn load_restricted(conn: &mut PgConnection, instrument_id: i64) -> Result<Option<Restricted>, ApiError> {
    sqlx::query_as(&format!("{RESTRICTED_SELECT} WHERE r.instrument_id = $1 GROUP BY r.instrument_id, i.symbol, i.name"))
        .bind(instrument_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| internal("failed to load the restricted list", e))
}

/// Every restricted instrument.
#[utoipa::path(
    get, path = "/admin/restricted-instruments", tag = "compliance",
    responses((status = 200, description = "The restricted list", body = Vec<Restricted>)),
    security(("bearer_token" = []))
)]
pub async fn list_restricted(State(state): State<AppState>) -> Result<Json<Vec<Restricted>>, ApiError> {
    sqlx::query_as(&format!("{RESTRICTED_SELECT} GROUP BY r.instrument_id, i.symbol, i.name ORDER BY r.instrument_id"))
        .fetch_all(state.pool())
        .await
        .map(Json)
        .map_err(|e| internal("failed to load the restricted list", e))
}

/// Restrict one instrument, or change its entry. The groups are replaced.
#[utoipa::path(
    put, path = "/admin/restricted-instruments/{instrument_id}", tag = "compliance",
    params(("instrument_id" = i64, Path, description = "Instrument id")),
    request_body = PutRestricted,
    responses(
        (status = 200, description = "Saved", body = Restricted),
        (status = 400, description = "Bad mode, groups or unknown group"),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("bearer_token" = []))
)]
pub async fn put_restricted(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(instrument_id): Path<i64>,
    Json(body): Json<PutRestricted>,
) -> Result<Json<Restricted>, ApiError> {
    let mut groups = body.group_ids.clone();
    groups.sort();
    groups.dedup();
    let mode = match body.mode {
        RestrictedMode::Block if !groups.is_empty() => return Err(bad_request("BLOCK takes no groups")),
        RestrictedMode::Block => "BLOCK",
        // An empty allow list would block everyone: that is BLOCK.
        RestrictedMode::AllowGroups if groups.is_empty() => {
            return Err(bad_request("ALLOW_GROUPS needs at least one group; use BLOCK to block everyone"))
        }
        RestrictedMode::AllowGroups => "ALLOW_GROUPS",
    };
    let reason = body.reason.map(|r| r.trim().to_string()).filter(|r| !r.is_empty());

    let ctx = "failed to save the restricted entry";
    let mut tx = state.pool().begin().await.map_err(|e| internal(ctx, e))?;
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM instrument WHERE id = $1)")
        .bind(instrument_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    if !known {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: "instrument not found".to_string() });
    }
    let found: i64 = sqlx::query_scalar("SELECT count(*) FROM user_group WHERE id = ANY($1)")
        .bind(&groups)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    if found != groups.len() as i64 {
        return Err(bad_request("unknown group"));
    }
    // Lock the entry so two edits do not mix their groups.
    sqlx::query("SELECT 1 FROM restricted_instrument WHERE instrument_id = $1 FOR UPDATE")
        .bind(instrument_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    let before = load_restricted(&mut tx, instrument_id).await?;
    sqlx::query(
        "INSERT INTO restricted_instrument (instrument_id, mode, reason, created_by) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (instrument_id) DO UPDATE SET mode = $2, reason = $3",
    )
    .bind(instrument_id)
    .bind(mode)
    .bind(&reason)
    .bind(auth.principal_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| internal(ctx, e))?;
    sqlx::query("DELETE FROM restricted_instrument_group WHERE instrument_id = $1")
        .bind(instrument_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    sqlx::query("INSERT INTO restricted_instrument_group (instrument_id, group_id) SELECT $1, unnest($2::uuid[])")
        .bind(instrument_id)
        .bind(&groups)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    let after = load_restricted(&mut tx, instrument_id).await?;
    if before != after {
        log_edit(&mut tx, &auth, "restricted", None, serde_json::json!({ "instrument_id": instrument_id, "before": before, "after": after })).await?;
    }
    tx.commit().await.map_err(|e| internal(ctx, e))?;
    after.map(Json).ok_or_else(|| internal(ctx, "entry missing after save"))
}

/// Lift the restriction on one instrument.
#[utoipa::path(
    delete, path = "/admin/restricted-instruments/{instrument_id}", tag = "compliance",
    params(("instrument_id" = i64, Path, description = "Instrument id")),
    responses((status = 204, description = "Removed"), (status = 404, description = "Not restricted")),
    security(("bearer_token" = []))
)]
pub async fn delete_restricted(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(instrument_id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    let ctx = "failed to remove the restricted entry";
    let mut tx = state.pool().begin().await.map_err(|e| internal(ctx, e))?;
    let before = load_restricted(&mut tx, instrument_id).await?;
    let Some(before) = before else {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: "instrument is not restricted".to_string() });
    };
    // The groups go with it (ON DELETE CASCADE).
    sqlx::query("DELETE FROM restricted_instrument WHERE instrument_id = $1")
        .bind(instrument_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    log_edit(&mut tx, &auth, "restricted", None, serde_json::json!({ "instrument_id": instrument_id, "before": before, "after": null })).await?;
    tx.commit().await.map_err(|e| internal(ctx, e))?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- portfolio rules and approval settings ----

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RuleKind {
    NoInstrumentClass,
    NoAssetClass,
    LongOnly,
}

impl RuleKind {
    fn as_str(self) -> &'static str {
        match self {
            RuleKind::NoInstrumentClass => "NO_INSTRUMENT_CLASS",
            RuleKind::NoAssetClass => "NO_ASSET_CLASS",
            RuleKind::LongOnly => "LONG_ONLY",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RuleBody {
    pub kind: RuleKind,
    /// An instrument class or an asset class. Not allowed for LONG_ONLY.
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalBody {
    /// In the portfolio base currency. Above zero.
    pub threshold_notional: f64,
    /// Minutes until a held order is canceled. 1 to 10080, default 1440.
    pub expires_after_minutes: Option<i32>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PortfolioCompliance {
    pub portfolio_id: Uuid,
    pub base_currency: Option<String>,
    pub rules: Vec<RuleBody>,
    pub approval: Option<ApprovalBody>,
}

/// The whole set is replaced. `approval: null` removes the threshold.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutPortfolioCompliance {
    pub rules: Vec<RuleBody>,
    pub approval: Option<ApprovalBody>,
}

/// A base currency of nothing or blanks is no base currency.
pub(crate) fn has_base(base: Option<&str>) -> bool {
    base.is_some_and(|b| !b.trim().is_empty())
}

pub(crate) const NO_BASE_MESSAGE: &str = "the portfolio needs a base currency while it has an approval threshold";

async fn load_portfolio(conn: &mut PgConnection, portfolio_id: Uuid) -> Result<Option<PortfolioCompliance>, ApiError> {
    let ctx = "failed to load the compliance settings";
    let base: Option<Option<String>> = sqlx::query_scalar("SELECT base_currency FROM portfolio WHERE id = $1")
        .bind(portfolio_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| internal(ctx, e))?;
    let Some(base_currency) = base else { return Ok(None) };
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, value FROM portfolio_rule WHERE portfolio_id = $1 ORDER BY kind, value")
            .bind(portfolio_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| internal(ctx, e))?;
    let rules = rows
        .into_iter()
        .map(|(kind, value)| {
            let kind = match kind.as_str() {
                "NO_INSTRUMENT_CLASS" => RuleKind::NoInstrumentClass,
                "NO_ASSET_CLASS" => RuleKind::NoAssetClass,
                "LONG_ONLY" => RuleKind::LongOnly,
                other => return Err(internal(ctx, format!("unknown rule kind {other}"))),
            };
            Ok(RuleBody { kind, value })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    let approval: Option<(f64, i32)> =
        sqlx::query_as("SELECT threshold_notional::float8, expires_after_minutes FROM portfolio_approval WHERE portfolio_id = $1")
            .bind(portfolio_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| internal(ctx, e))?;
    let approval = approval.map(|(t, m)| ApprovalBody { threshold_notional: t, expires_after_minutes: Some(m) });
    Ok(Some(PortfolioCompliance { portfolio_id, base_currency, rules, approval }))
}

/// Check the rules. Returns them sorted, without repeats.
fn check_rules(rules: &[RuleBody]) -> Result<Vec<(&'static str, Option<String>)>, ApiError> {
    let mut out = Vec::new();
    for rule in rules {
        let value = match (rule.kind, rule.value.as_deref()) {
            (RuleKind::LongOnly, None) => None,
            (RuleKind::LongOnly, Some(_)) => return Err(bad_request("LONG_ONLY takes no value")),
            (_, None) => return Err(bad_request(format!("{} needs a value", rule.kind.as_str()))),
            (RuleKind::NoInstrumentClass, Some(v)) if INSTRUMENT_CLASSES.contains(&v) => Some(v.to_string()),
            (RuleKind::NoInstrumentClass, Some(v)) => return Err(bad_request(format!("unknown instrument class: {v}"))),
            (RuleKind::NoAssetClass, Some(v)) if ASSET_CLASSES.contains(&v) => Some(v.to_string()),
            (RuleKind::NoAssetClass, Some(v)) => return Err(bad_request(format!("unknown asset class: {v}"))),
        };
        out.push((rule.kind.as_str(), value));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The threshold and timeout, checked.
fn check_approval(approval: &ApprovalBody) -> Result<(f64, i32), ApiError> {
    if !approval.threshold_notional.is_finite() || approval.threshold_notional <= 0.0 {
        return Err(bad_request("threshold_notional must be greater than zero"));
    }
    let minutes = approval.expires_after_minutes.unwrap_or(DEFAULT_EXPIRY_MINUTES);
    if !(1..=MAX_EXPIRY_MINUTES).contains(&minutes) {
        return Err(bad_request(format!("expires_after_minutes must be from 1 to {MAX_EXPIRY_MINUTES}")));
    }
    Ok((approval.threshold_notional, minutes))
}

/// The rules, approval threshold and base currency of one portfolio.
#[utoipa::path(
    get, path = "/admin/portfolios/{id}/compliance", tag = "compliance", operation_id = "get_portfolio_compliance",
    params(("id" = Uuid, Path, description = "Portfolio id")),
    responses((status = 200, description = "Settings", body = PortfolioCompliance), (status = 404, description = "Unknown portfolio")),
    security(("bearer_token" = []))
)]
pub async fn get_portfolio(State(state): State<AppState>, Path(id): Path<Uuid>) -> Result<Json<PortfolioCompliance>, ApiError> {
    let mut conn = state.pool().acquire().await.map_err(|e| internal("failed to load the compliance settings", e))?;
    load_portfolio(&mut conn, id).await?.map(Json).ok_or_else(portfolio_not_found)
}

fn portfolio_not_found() -> ApiError {
    ApiError { status: StatusCode::NOT_FOUND, message: "portfolio not found".to_string() }
}

/// Replace the rules and the approval threshold of one portfolio, in one transaction.
#[utoipa::path(
    put, path = "/admin/portfolios/{id}/compliance", tag = "compliance", operation_id = "put_portfolio_compliance",
    params(("id" = Uuid, Path, description = "Portfolio id")),
    request_body = PutPortfolioCompliance,
    responses(
        (status = 200, description = "Saved", body = PortfolioCompliance),
        (status = 400, description = "Bad rule, class, threshold or timeout"),
        (status = 404, description = "Unknown portfolio"),
        (status = 422, description = "A threshold needs a base currency"),
    ),
    security(("bearer_token" = []))
)]
pub async fn put_portfolio(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<Uuid>,
    Json(body): Json<PutPortfolioCompliance>,
) -> Result<Json<PortfolioCompliance>, ApiError> {
    let rules = check_rules(&body.rules)?;
    let approval = body.approval.as_ref().map(check_approval).transpose()?;

    let ctx = "failed to save the compliance settings";
    let mut tx = state.pool().begin().await.map_err(|e| internal(ctx, e))?;
    // The portfolio row lock also orders this against a base currency edit.
    sqlx::query("SELECT 1 FROM portfolio WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    let before = load_portfolio(&mut tx, id).await?.ok_or_else(portfolio_not_found)?;
    if approval.is_some() && !has_base(before.base_currency.as_deref()) {
        return Err(unprocessable(NO_BASE_MESSAGE));
    }
    sqlx::query("DELETE FROM portfolio_rule WHERE portfolio_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(ctx, e))?;
    for (kind, value) in &rules {
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(kind)
            .bind(value)
            .execute(&mut *tx)
            .await
            .map_err(|e| internal(ctx, e))?;
    }
    match approval {
        Some((threshold, minutes)) => {
            sqlx::query(
                "INSERT INTO portfolio_approval (portfolio_id, threshold_notional, expires_after_minutes) VALUES ($1, $2, $3) \
                 ON CONFLICT (portfolio_id) DO UPDATE SET threshold_notional = $2, expires_after_minutes = $3, updated_at = now()",
            )
            .bind(id)
            .bind(threshold)
            .bind(minutes)
            .execute(&mut *tx)
            .await
            .map_err(|e| internal(ctx, e))?;
        }
        None => {
            sqlx::query("DELETE FROM portfolio_approval WHERE portfolio_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| internal(ctx, e))?;
        }
    }
    let after = load_portfolio(&mut tx, id).await?.ok_or_else(portfolio_not_found)?;
    let detail = serde_json::json!({
        "before": { "rules": before.rules, "approval": before.approval },
        "after": { "rules": after.rules, "approval": after.approval },
    });
    log_edit(&mut tx, &auth, "portfolio", Some(id), detail).await?;
    tx.commit().await.map_err(|e| internal(ctx, e))?;
    Ok(Json(after))
}

// ---- approvals ----

/// Held orders on the portfolios where the caller may approve. Empty for a caller who may approve nowhere.
#[utoipa::path(
    get, path = "/approvals", tag = "compliance",
    responses((status = 200, description = "Orders waiting for a decision (empty for a non-approver)", body = Vec<PendingOrder>)),
    security(("bearer_token" = []))
)]
pub async fn list_approvals(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Result<Json<Vec<PendingOrder>>, ApiError> {
    approvals::pending(state.pool(), &auth).await.map(Json)
}

/// Approve a held order. The gate runs again; the body says what happened.
#[utoipa::path(
    post, path = "/approvals/{order_id}/approve", tag = "compliance", operation_id = "approve_order",
    params(("order_id" = Uuid, Path, description = "Order id")),
    responses(
        (status = 200, description = "Outcome", body = ApprovalOutcome),
        (status = 403, description = "Not allowed, or your own order"),
        (status = 503, description = "The broker is not connected; the order stays held"),
    ),
    security(("bearer_token" = []))
)]
pub async fn approve(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id): Path<Uuid>,
) -> Result<Json<ApprovalOutcome>, ApiError> {
    approvals::approve(&state, &auth, order_id).await.map(Json)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectBody {
    pub reason: String,
}

/// Reject a held order. It is canceled with the reason.
#[utoipa::path(
    post, path = "/approvals/{order_id}/reject", tag = "compliance", operation_id = "reject_order",
    params(("order_id" = Uuid, Path, description = "Order id")),
    request_body = RejectBody,
    responses(
        (status = 204, description = "Rejected"),
        (status = 400, description = "Reason is empty"),
        (status = 403, description = "Not allowed, or your own order"),
        (status = 409, description = "Not waiting for approval"),
    ),
    security(("bearer_token" = []))
)]
pub async fn reject(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id): Path<Uuid>,
    Json(body): Json<RejectBody>,
) -> Result<StatusCode, ApiError> {
    approvals::reject(&state, &auth, order_id, body.reason).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_entry::tests::{held_order, synthetic_world};

    async fn admin_ctx(pool: &sqlx::PgPool) -> AuthContext {
        let (id, code) = crate::handlers::tests::seed_principal(pool, "ca-admin").await;
        AuthContext::machine(id, code)
    }

    async fn pool() -> sqlx::PgPool {
        crate::strategies::test_support::dev_pool().await
    }

    async fn manage(pool: &sqlx::PgPool, principal: Uuid, pf: Uuid) {
        sqlx::query("INSERT INTO portfolio_person_access (portfolio_id, principal_id, access) VALUES ($1, $2, 'manage')")
            .bind(pf).bind(principal).execute(pool).await.unwrap();
    }

    async fn group(pool: &sqlx::PgPool) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO user_group (id, name) VALUES ($1, $2)").bind(id).bind(format!("g-{id}")).execute(pool).await.unwrap();
        id
    }

    async fn portfolio(pool: &sqlx::PgPool, base: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status, base_currency) VALUES ($1, $2, 'n', 'ACTIVE', $3)")
            .bind(id).bind(format!("ca-{id}")).bind(base).execute(pool).await.unwrap();
        id
    }

    async fn put_r(state: &AppState, auth: &AuthContext, inst: i64, mode: RestrictedMode, groups: Vec<Uuid>) -> Result<Json<Restricted>, ApiError> {
        put_restricted(State(state.clone()), Extension(auth.clone()), Path(inst), Json(PutRestricted { mode, reason: Some("why".into()), group_ids: groups })).await
    }

    async fn put_p(state: &AppState, auth: &AuthContext, pf: Uuid, rules: Vec<RuleBody>, approval: Option<ApprovalBody>) -> Result<Json<PortfolioCompliance>, ApiError> {
        put_portfolio(State(state.clone()), Extension(auth.clone()), Path(pf), Json(PutPortfolioCompliance { rules, approval })).await
    }

    fn appr(t: f64, m: Option<i32>) -> Option<ApprovalBody> {
        Some(ApprovalBody { threshold_notional: t, expires_after_minutes: m })
    }

    fn rule(kind: RuleKind, value: Option<&str>) -> RuleBody {
        RuleBody { kind, value: value.map(Into::into) }
    }

    async fn setup() -> (AppState, AuthContext) {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = crate::strategies::test_support::state(pool.clone());
        let auth = admin_ctx(&pool).await;
        (state, auth)
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn a_restriction_on_a_removed_instrument_stays_listed_and_removable() {
        let (state, auth) = setup().await;
        let inst: i64 = 9_000_000_000_123;
        sqlx::query("INSERT INTO restricted_instrument (instrument_id, mode) VALUES ($1, 'BLOCK')").bind(inst).execute(state.pool()).await.unwrap();
        let Json(all) = list_restricted(State(state.clone())).await.unwrap();
        let row = all.iter().find(|r| r.instrument_id == inst).expect("listed");
        assert_eq!((row.symbol.as_str(), row.name.as_str()), ("", ""));
        assert_eq!(delete_restricted(State(state.clone()), Extension(auth.clone()), Path(inst)).await.unwrap(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn put_restricted_stores_mode_and_groups() {
        let (state, auth) = setup().await;
        let inst = crate::handlers::tests::seed_instrument(state.pool(), "CAR1").await;
        let (g1, g2) = (group(state.pool()).await, group(state.pool()).await);
        let Json(saved) = put_r(&state, &auth, inst, RestrictedMode::AllowGroups, vec![g1, g2, g1]).await.unwrap();
        let mut want = vec![g1, g2];
        want.sort();
        assert_eq!((saved.mode.as_str(), saved.group_ids.clone()), ("ALLOW_GROUPS", want));
        // A second PUT replaces the groups; BLOCK takes none.
        let Json(saved) = put_r(&state, &auth, inst, RestrictedMode::Block, vec![]).await.unwrap();
        assert_eq!((saved.mode.as_str(), saved.group_ids.len()), ("BLOCK", 0));
        // The same PUT again changes nothing and logs nothing.
        let edits = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM risk_event WHERE action = 'compliance_edit' AND actor_principal_id = $1")
            .bind(auth.principal_id).fetch_one(state.pool());
        let n = edits().await.unwrap();
        put_r(&state, &auth, inst, RestrictedMode::Block, vec![]).await.unwrap();
        assert_eq!(edits().await.unwrap(), n);
        let Json(all) = list_restricted(State(state.clone())).await.unwrap();
        assert!(all.iter().any(|r| r.instrument_id == inst && r.reason.as_deref() == Some("why")));
        assert!(all.iter().any(|r| r.instrument_id == inst && !r.symbol.is_empty()));
        assert_eq!(put_r(&state, &auth, inst, RestrictedMode::Block, vec![g1]).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        assert_eq!(delete_restricted(State(state.clone()), Extension(auth.clone()), Path(inst)).await.unwrap(), StatusCode::NO_CONTENT);
        let again = delete_restricted(State(state.clone()), Extension(auth.clone()), Path(inst)).await.unwrap_err();
        assert_eq!(again.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn allow_groups_with_no_group_is_refused_on_write() {
        let (state, auth) = setup().await;
        let inst = crate::handlers::tests::seed_instrument(state.pool(), "CAR2").await;
        let err = put_r(&state, &auth, inst, RestrictedMode::AllowGroups, vec![]).await.unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("BLOCK"), "{}", err.message);
        // Unknown group and unknown instrument.
        let err = put_r(&state, &auth, inst, RestrictedMode::AllowGroups, vec![Uuid::new_v4()]).await.unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        let err = put_r(&state, &auth, i64::MAX, RestrictedMode::Block, vec![]).await.unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        let Json(all) = list_restricted(State(state.clone())).await.unwrap();
        assert!(all.iter().all(|r| r.instrument_id != inst));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn unknown_class_value_is_refused() {
        let (state, auth) = setup().await;
        let pf = portfolio(state.pool(), Some("USD")).await;
        for bad in [
            rule(RuleKind::NoInstrumentClass, Some("EQUITY")),
            rule(RuleKind::NoAssetClass, Some("SPOT")),
            rule(RuleKind::NoAssetClass, None),
            rule(RuleKind::LongOnly, Some("x")),
        ] {
            let err = put_p(&state, &auth, pf, vec![bad], None).await.unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{}", err.message);
        }
        let Json(ok) = put_p(
            &state, &auth, pf,
            vec![rule(RuleKind::LongOnly, None), rule(RuleKind::NoAssetClass, Some("FX")), rule(RuleKind::LongOnly, None)],
            None,
        ).await.unwrap();
        assert_eq!(ok.rules.len(), 2);
        // The set is replaced.
        let Json(ok) = put_p(&state, &auth, pf, vec![], None).await.unwrap();
        assert!(ok.rules.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn threshold_must_be_positive() {
        let (state, auth) = setup().await;
        let pf = portfolio(state.pool(), Some("USD")).await;
        for (t, m) in [(0.0, None), (-5.0, None), (f64::NAN, None), (f64::INFINITY, None), (10.0, Some(0)), (10.0, Some(10081)), (10.0, Some(-1))] {
            let err = put_p(&state, &auth, pf, vec![], appr(t, m)).await.unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{t} {m:?}");
        }
        let Json(ok) = put_p(&state, &auth, pf, vec![], appr(250.0, None)).await.unwrap();
        assert_eq!(ok.approval, appr(250.0, Some(1440)));
        let Json(ok) = put_p(&state, &auth, pf, vec![], appr(300.0, Some(60))).await.unwrap();
        assert_eq!(ok.approval, appr(300.0, Some(60)));
        // null clears it.
        let Json(ok) = put_p(&state, &auth, pf, vec![], None).await.unwrap();
        assert!(ok.approval.is_none());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn threshold_needs_a_base_currency_and_base_stays_while_it_exists() {
        let (state, auth) = setup().await;
        for base in [None, Some("  ")] {
            let pf = portfolio(state.pool(), base).await;
            let err = put_p(&state, &auth, pf, vec![], appr(10.0, None)).await.unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(err.message.contains("base currency"), "{}", err.message);
            // Rules alone are fine without a base currency.
            put_p(&state, &auth, pf, vec![rule(RuleKind::LongOnly, None)], None).await.unwrap();
        }
        let pf = portfolio(state.pool(), Some("USD")).await;
        put_p(&state, &auth, pf, vec![], appr(10.0, None)).await.unwrap();
        // Clearing the base currency is refused while the threshold exists; changing it is fine.
        let clear = |base: &str| crate::admin::UpdatePortfolio {
            code: None, name: None, status: None, base_currency: Some(base.into()), default_account_id: None,
        };
        let update = |body| crate::admin::update_portfolio(State(state.clone()), Extension(auth.clone()), Path(pf), Json(body));
        assert!(update(clear("")).await.is_err());
        assert!(update(clear("  ")).await.is_err());
        update(clear("EUR")).await.unwrap();
        put_p(&state, &auth, pf, vec![], None).await.unwrap();
        update(clear("")).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn admin_writes_log_a_risk_event() {
        let (state, auth) = setup().await;
        let pf = portfolio(state.pool(), Some("USD")).await;
        let inst = crate::handlers::tests::seed_instrument(state.pool(), "CAR3").await;
        put_p(&state, &auth, pf, vec![rule(RuleKind::LongOnly, None)], appr(10.0, None)).await.unwrap();
        put_r(&state, &auth, inst, RestrictedMode::Block, vec![]).await.unwrap();
        delete_restricted(State(state.clone()), Extension(auth.clone()), Path(inst)).await.unwrap();
        let (n, detail): (i64, Option<String>) = sqlx::query_as(
            "SELECT count(*), max(detail) FROM risk_event WHERE action = 'compliance_edit' AND actor_principal_id = $1 AND portfolio_id = $2",
        ).bind(auth.principal_id).bind(pf).fetch_one(state.pool()).await.unwrap();
        assert_eq!(n, 1);
        let detail: serde_json::Value = serde_json::from_str(&detail.unwrap()).unwrap();
        assert_eq!(detail["before"]["rules"].as_array().unwrap().len(), 0);
        assert_eq!(detail["after"]["rules"][0]["kind"], "LONG_ONLY");
        assert_eq!(detail["after"]["approval"]["threshold_notional"], 10.0);
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM risk_event WHERE action = 'compliance_edit' AND actor_principal_id = $1 AND portfolio_id IS NULL")
            .bind(auth.principal_id).fetch_one(state.pool()).await.unwrap();
        assert_eq!(n, 2, "one for the put, one for the delete");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn approve_route_maps_self_approval_to_403() {
        let (state, me, pf, inst, _venue) = synthetic_world("CAA1").await;
        let id: Uuid = held_order(&state, &me, pf, inst).await.parse().unwrap();
        sqlx::query("UPDATE principal_role SET role_code = 'pm' WHERE principal_id = $1").bind(me.principal_id).execute(state.pool()).await.unwrap();
        let err = approve(State(state.clone()), Extension(me.clone()), Path(id)).await.unwrap_err();
        assert_eq!((err.status, err.message.as_str()), (StatusCode::FORBIDDEN, "cannot_approve_own_order"));
        let err = reject(State(state.clone()), Extension(me.clone()), Path(id), Json(RejectBody { reason: "no".into() })).await.unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        let Json(list) = list_approvals(State(state.clone()), Extension(me.clone())).await.unwrap();
        assert!(list.iter().any(|p| p.order_id == id));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn reject_needs_a_reason() {
        let (state, me, pf, inst, _venue) = synthetic_world("CAA2").await;
        let id: Uuid = held_order(&state, &me, pf, inst).await.parse().unwrap();
        let (pm_id, pm_code) = crate::handlers::tests::seed_principal(state.pool(), "ca-pm").await;
        manage(state.pool(), pm_id, pf).await;
        let pm = AuthContext::machine(pm_id, pm_code);
        for reason in ["", "   "] {
            let err = reject(State(state.clone()), Extension(pm.clone()), Path(id), Json(RejectBody { reason: reason.into() })).await.unwrap_err();
            assert_eq!((err.status, err.message.as_str()), (StatusCode::BAD_REQUEST, "reason_required"));
        }
        let ok = reject(State(state.clone()), Extension(pm), Path(id), Json(RejectBody { reason: "too big".into() })).await.unwrap();
        assert_eq!(ok, StatusCode::NO_CONTENT);
    }

    #[test]
    fn rule_lists_match_the_database_checks() {
        let sql = include_str!("../db/migrations/ods/oms/0092_COMPLIANCE.sql");
        for c in INSTRUMENT_CLASSES.iter().chain(ASSET_CLASSES.iter()) {
            assert!(sql.contains(&format!("'{c}'")), "{c}");
        }
    }
}
