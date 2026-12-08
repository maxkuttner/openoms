//! HTTP routes of the kill switch: kill, resume and status. People only:
//! a strategy token gets 403. Scope rights come from the role permissions
//! `risk.*`; an admin holds all of them and is the only one for `all`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::handlers::{forbidden, internal, ApiError};
use crate::risk_kill::{self, Actor, KillReport, KillScope, ResumeTarget};

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScopeBody {
    Own,
    Managed,
    All,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KillBody {
    pub scope: ScopeBody,
    pub flatten: bool,
}

/// Name one target: a portfolio, a person, or `all`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeBody {
    pub portfolio_id: Option<Uuid>,
    pub principal_id: Option<Uuid>,
    pub all: Option<bool>,
}

#[derive(Debug, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct PortfolioStateRow {
    pub portfolio_id: Uuid,
    pub code: String,
    pub state: String,
    pub state_scope: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct HaltedPrincipal {
    pub principal_id: Uuid,
    pub code: String,
    pub halted_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct RiskEventRow {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub actor_principal_id: Option<Uuid>,
    pub action: String,
    pub scope: String,
    pub portfolio_id: Option<Uuid>,
    pub target_principal_id: Option<Uuid>,
    pub flatten: bool,
    pub cancelled: i32,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RiskStatus {
    pub portfolios: Vec<PortfolioStateRow>,
    pub halted_principals: Vec<HaltedPrincipal>,
    pub events: Vec<RiskEventRow>,
    /// Kill scopes the caller may use: a subset of own, managed, all.
    pub kill_scopes: Vec<String>,
}

fn bad_request(message: &str) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.to_string() }
}

fn parse<'a, T: Deserialize<'a>>(body: &'a Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| bad_request(&format!("bad request body: {e}")))
}

/// The caller as an actor. Strategies and other machines are refused.
async fn caller(state: &AppState, auth: &AuthContext) -> Result<Actor, ApiError> {
    let human: Option<bool> = sqlx::query_scalar("SELECT principal_type = 'HUMAN' FROM principal WHERE id = $1")
        .bind(auth.principal_id)
        .fetch_optional(state.pool())
        .await
        .map_err(|e| internal("failed to read the caller", e))?;
    if human != Some(true) {
        return Err(forbidden());
    }
    let is_admin = crate::admin_bootstrap::is_active_admin(state.pool(), auth.principal_id)
        .await
        .map_err(|e| internal("failed to read the caller", e))?;
    Ok(Actor { principal_id: auth.principal_id, is_admin })
}

/// Does the actor hold `perm` on at least one portfolio? Admins hold all.
async fn holds(state: &AppState, actor: &Actor, perm: Permission) -> Result<bool, ApiError> {
    if actor.is_admin {
        return Ok(true);
    }
    let rows = authz::visible_portfolios(state.pool(), actor.principal_id, perm)
        .await
        .map_err(|e| internal("permission check failed", e))?;
    Ok(!rows.is_empty())
}

/// The scopes the caller may kill, decided as the kill route does.
async fn kill_scopes(state: &AppState, actor: &Actor) -> Result<Vec<String>, ApiError> {
    let mut out = Vec::new();
    if holds(state, actor, Permission::KillOwn).await? {
        out.push("own".to_string());
    }
    if holds(state, actor, Permission::KillManaged).await? {
        out.push("managed".to_string());
    }
    if actor.is_admin {
        out.push("all".to_string());
    }
    Ok(out)
}

/// Stop trading: halt, cancel and (if asked) flatten.
#[utoipa::path(
    post, path = "/risk/kill", tag = "risk",
    request_body = KillBody,
    responses(
        (status = 200, description = "Killed", body = KillReport),
        (status = 400, description = "Bad body, or flatten with scope own"),
        (status = 403, description = "Scope not allowed, or flatten without MFA"),
        (status = 404, description = "No managed portfolio"),
    ),
    security(("bearer_token" = []))
)]
pub async fn kill(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Json<KillReport>, ApiError> {
    let actor = caller(&state, &auth).await?;
    let body: KillBody = parse(&body)?;
    // A kill without flatten only cuts risk, so it needs no MFA. A flatten
    // sends orders and skips the order path's MFA check: it needs one.
    if body.flatten {
        authz::require_mfa(&auth)?;
    }
    let (scope, perm) = match body.scope {
        ScopeBody::Own => (KillScope::Own, Some(Permission::KillOwn)),
        ScopeBody::Managed => (KillScope::Managed, Some(Permission::KillManaged)),
        ScopeBody::All => (KillScope::All, None),
    };
    let allowed = match perm {
        Some(perm) => holds(&state, &actor, perm).await?,
        None => actor.is_admin,
    };
    if !allowed {
        return Err(forbidden());
    }
    tracing::warn!(actor = %actor.principal_id, ?scope, flatten = body.flatten, "kill switch");
    risk_kill::kill(&state, &actor, scope, body.flatten).await.map(Json)
}

/// Lift a halt of a portfolio, a person, or everything.
#[utoipa::path(
    post, path = "/risk/resume", tag = "risk",
    request_body = ResumeBody,
    responses(
        (status = 204, description = "Resumed"),
        (status = 400, description = "Not exactly one target"),
        (status = 403, description = "The kill has a wider scope than the caller"),
        (status = 404, description = "Portfolio not found"),
    ),
    security(("bearer_token" = []))
)]
pub async fn resume(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    authz::require_mfa(&auth)?;
    let actor = caller(&state, &auth).await?;
    let body: ResumeBody = parse(&body)?;
    let all = body.all == Some(true);
    let target = match (body.portfolio_id, body.principal_id, all) {
        (Some(id), None, false) => {
            if !actor.is_admin {
                authz::require(state.pool(), actor.principal_id, Permission::Resume, id).await?;
            }
            ResumeTarget::Portfolio(id)
        }
        (None, Some(id), false) => {
            if !holds(&state, &actor, Permission::Resume).await? {
                return Err(forbidden());
            }
            ResumeTarget::Principal(id)
        }
        (None, None, true) => ResumeTarget::All,
        _ => return Err(bad_request("give exactly one of portfolio_id, principal_id, all")),
    };
    tracing::warn!(actor = %actor.principal_id, ?target, "resume");
    risk_kill::resume(&state, &actor, target).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// States, halted people and the last 20 events the caller may see.
#[utoipa::path(
    get, path = "/risk/status", tag = "risk",
    responses((status = 200, description = "Risk status", body = RiskStatus), (status = 403, description = "Not a person")),
    security(("bearer_token" = []))
)]
pub async fn status(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Result<Json<RiskStatus>, ApiError> {
    let actor = caller(&state, &auth).await?;
    let fail = |e| internal("failed to read the risk status", e);
    // Admins see all rows: a NULL filter means no filter.
    let visible: Option<Vec<Uuid>> = if actor.is_admin {
        None
    } else {
        Some(authz::visible_portfolios(state.pool(), actor.principal_id, Permission::PositionsView).await.map_err(fail)?)
    };
    let portfolios = sqlx::query_as::<_, PortfolioStateRow>(
        "SELECT id AS portfolio_id, code, trading_state AS state, state_scope FROM portfolio \
         WHERE $1::uuid[] IS NULL OR id = ANY($1) ORDER BY code",
    )
    .bind(&visible)
    .fetch_all(state.pool())
    .await
    .map_err(fail)?;
    // A person sees their own halt and that of people on portfolios they manage.
    let halted_principals = sqlx::query_as::<_, HaltedPrincipal>(
        "SELECT h.principal_id, p.code, h.halted_at FROM principal_halt h JOIN principal p ON p.id = h.principal_id \
         WHERE $2 OR h.principal_id = $1 OR h.principal_id IN \
           (SELECT t.principal_id FROM portfolio_access a JOIN portfolio_access t ON t.portfolio_id = a.portfolio_id \
             WHERE a.principal_id = $1 AND a.role_code = 'pm') \
         ORDER BY h.halted_at",
    )
    .bind(actor.principal_id)
    .bind(actor.is_admin)
    .fetch_all(state.pool())
    .await
    .map_err(fail)?;
    let events = sqlx::query_as::<_, RiskEventRow>(
        "SELECT id, at, actor_principal_id, action, scope, portfolio_id, target_principal_id, flatten, cancelled, detail \
         FROM risk_event \
         WHERE $3 OR actor_principal_id = $1 OR target_principal_id = $1 OR portfolio_id = ANY($2) \
         ORDER BY at DESC LIMIT 20",
    )
    .bind(actor.principal_id)
    .bind(visible.clone().unwrap_or_default())
    .bind(actor.is_admin)
    .fetch_all(state.pool())
    .await
    .map_err(fail)?;
    let kill_scopes = kill_scopes(&state, &actor).await?;
    Ok(Json(RiskStatus { portfolios, halted_principals, events, kill_scopes }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz_schema_tests::migrated_db;
    use crate::strategies::test_support as t;
    use sqlx::PgPool;

    struct World {
        pool: PgPool,
        state: AppState,
    }

    async fn world() -> World {
        let pool = migrated_db().await;
        let state = t::state(pool.clone());
        World { pool, state }
    }

    /// A person with a role who may trade the portfolio (when given).
    async fn person(w: &World, role: &str, portfolio: Option<Uuid>) -> AuthContext {
        let id = t::user(&w.pool, if role == "admin" { "viewer" } else { role }, "ACTIVE").await;
        if role == "admin" {
            sqlx::query("INSERT INTO principal_admin (principal_id, granted_by) VALUES ($1, 'test')").bind(id).execute(&w.pool).await.unwrap();
        }
        if let Some(pf) = portfolio {
            t::grant(&w.pool, id, pf, true).await;
        }
        let code: String = sqlx::query_scalar("SELECT code FROM principal WHERE id = $1").bind(id).fetch_one(&w.pool).await.unwrap();
        AuthContext::machine(id, code)
    }

    async fn post_kill(w: &World, who: &AuthContext, body: &str) -> Result<Json<KillReport>, ApiError> {
        kill(State(w.state.clone()), Extension(who.clone()), Bytes::from(body.to_string())).await
    }

    async fn post_resume(w: &World, who: &AuthContext, body: &str) -> Result<StatusCode, ApiError> {
        resume(State(w.state.clone()), Extension(who.clone()), Bytes::from(body.to_string())).await
    }

    async fn pf_state(w: &World, pf: Uuid) -> (String, Option<String>) {
        sqlx::query_as("SELECT trading_state, state_scope FROM portfolio WHERE id = $1").bind(pf).fetch_one(&w.pool).await.unwrap()
    }

    fn code(r: Result<impl Sized, ApiError>) -> StatusCode {
        r.err().expect("expected an error").status
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trader_cannot_use_a_wider_scope() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let trader = person(&w, "trader", Some(pf)).await;
        assert_eq!(code(post_kill(&w, &trader, r#"{"scope":"managed","flatten":false}"#).await), StatusCode::FORBIDDEN);
        assert_eq!(code(post_kill(&w, &trader, r#"{"scope":"all","flatten":false}"#).await), StatusCode::FORBIDDEN);
        assert_eq!(pf_state(&w, pf).await.0, "ACTIVE");
        // Their own scope works.
        let _ = post_kill(&w, &trader, r#"{"scope":"own","flatten":false}"#).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pm_cannot_kill_all() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let pm = person(&w, "pm", Some(pf)).await;
        assert_eq!(code(post_kill(&w, &pm, r#"{"scope":"all","flatten":false}"#).await), StatusCode::FORBIDDEN);
        let _ = post_kill(&w, &pm, r#"{"scope":"managed","flatten":false}"#).await.unwrap();
        assert_eq!(pf_state(&w, pf).await, ("HALTED".into(), Some("pm".into())));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn status_lists_the_kill_scopes_of_the_caller() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let mut got = Vec::new();
        for role in ["viewer", "trader", "pm", "admin"] {
            let who = person(&w, role, Some(pf)).await;
            got.push(status(State(w.state.clone()), Extension(who)).await.unwrap().0.kill_scopes);
        }
        assert_eq!(got[0], Vec::<String>::new());
        assert_eq!(got[1], ["own"]);
        assert_eq!(got[2], ["own", "managed"]);
        assert_eq!(got[3], ["own", "managed", "all"]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn viewer_cannot_kill() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let viewer = person(&w, "viewer", Some(pf)).await;
        for scope in ["own", "managed", "all"] {
            let body = format!(r#"{{"scope":"{scope}","flatten":false}}"#);
            assert_eq!(code(post_kill(&w, &viewer, &body).await), StatusCode::FORBIDDEN, "{scope}");
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn admin_kill_all_is_allowed() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let admin = person(&w, "admin", None).await;
        let report = post_kill(&w, &admin, r#"{"scope":"all","flatten":false}"#).await.unwrap().0;
        assert!(report.halted_portfolios.contains(&pf));
        assert_eq!(pf_state(&w, pf).await, ("HALTED".into(), Some("admin".into())));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pm_cannot_resume_an_admin_kill() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let admin = person(&w, "admin", None).await;
        let pm = person(&w, "pm", Some(pf)).await;
        let _ = post_kill(&w, &admin, r#"{"scope":"all","flatten":false}"#).await.unwrap();
        let body = format!(r#"{{"portfolio_id":"{pf}"}}"#);
        assert_eq!(code(post_resume(&w, &pm, &body).await), StatusCode::FORBIDDEN);
        assert_eq!(pf_state(&w, pf).await.0, "HALTED");
        assert_eq!(post_resume(&w, &admin, &body).await.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(pf_state(&w, pf).await, ("ACTIVE".into(), None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pm_resumes_a_daily_loss_trip_on_a_managed_portfolio() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let pm = person(&w, "pm", Some(pf)).await;
        sqlx::query("UPDATE portfolio SET trading_state = 'HALTED', state_scope = 'limit' WHERE id = $1").bind(pf).execute(&w.pool).await.unwrap();
        let body = format!(r#"{{"portfolio_id":"{pf}"}}"#);
        assert_eq!(post_resume(&w, &pm, &body).await.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(pf_state(&w, pf).await, ("ACTIVE".into(), None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn status_hides_portfolios_the_caller_cannot_see() {
        let w = world().await;
        let (mine, other) = (t::portfolio(&w.pool).await, t::portfolio(&w.pool).await);
        let pm = person(&w, "pm", Some(mine)).await;
        let stranger = person(&w, "trader", Some(other)).await;
        let _ = post_kill(&w, &pm, r#"{"scope":"managed","flatten":false}"#).await.unwrap();
        let _ = post_kill(&w, &stranger, r#"{"scope":"own","flatten":false}"#).await.unwrap();
        let seen = status(State(w.state.clone()), Extension(pm.clone())).await.unwrap().0;
        let ids: Vec<Uuid> = seen.portfolios.iter().map(|p| p.portfolio_id).collect();
        assert_eq!(ids, vec![mine]);
        assert_eq!(seen.portfolios[0].state, "HALTED");
        assert!(seen.halted_principals.iter().all(|h| h.principal_id != stranger.principal_id));
        assert!(seen.events.iter().all(|e| e.actor_principal_id != Some(stranger.principal_id)));
        assert!(!seen.events.is_empty());
        let admin = person(&w, "admin", None).await;
        let all = status(State(w.state.clone()), Extension(admin)).await.unwrap().0;
        assert!(all.portfolios.len() >= 2);
        assert!(all.halted_principals.iter().any(|h| h.principal_id == stranger.principal_id));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn bad_body_is_400() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let pm = person(&w, "pm", Some(pf)).await;
        for body in ["", "{}", r#"{"scope":"everything","flatten":true}"#, r#"{"scope":"own"}"#] {
            assert_eq!(code(post_kill(&w, &pm, body).await), StatusCode::BAD_REQUEST, "{body}");
        }
        let other = Uuid::new_v4();
        for body in ["{}", r#"{"all":false}"#, &format!(r#"{{"all":true,"portfolio_id":"{other}"}}"#), "nope"] {
            assert_eq!(code(post_resume(&w, &pm, body).await), StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn strategy_token_gets_403() {
        let w = world().await;
        let strategy = t::strategy_principal(&w.pool).await;
        let who = AuthContext::machine(strategy, "strat".into());
        assert_eq!(code(post_kill(&w, &who, r#"{"scope":"own","flatten":false}"#).await), StatusCode::FORBIDDEN);
        assert_eq!(code(post_resume(&w, &who, r#"{"all":true}"#).await), StatusCode::FORBIDDEN);
        assert_eq!(code(status(State(w.state.clone()), Extension(who)).await), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_session_without_mfa_is_refused() {
        let w = world().await;
        let mut pm = person(&w, "pm", None).await;
        pm.auth_method = crate::auth::AuthMethod::Local;
        let body = format!(r#"{{"all":true}}"#);
        assert_eq!(post_resume(&w, &pm, &body).await.unwrap_err().message, crate::authz::MFA_REQUIRED_BODY);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn mfa_is_needed_for_flatten_and_resume_only() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let mut pm = person(&w, "pm", Some(pf)).await;
        pm.auth_method = crate::auth::AuthMethod::Local;
        let _ = post_kill(&w, &pm, r#"{"scope":"managed","flatten":false}"#).await.unwrap();
        let e = post_kill(&w, &pm, r#"{"scope":"managed","flatten":true}"#).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::FORBIDDEN, crate::authz::MFA_REQUIRED_BODY));
        let body = format!(r#"{{"portfolio_id":"{pf}"}}"#);
        let e = post_resume(&w, &pm, &body).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::FORBIDDEN, crate::authz::MFA_REQUIRED_BODY));
        assert_eq!(pf_state(&w, pf).await.0, "HALTED");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn host_token_gets_403() {
        let w = world().await;
        let who = AuthContext { principal_id: Uuid::nil(), principal_code: "host-cli".into(), auth_method: crate::auth::AuthMethod::HostCli, mfa: false };
        assert_eq!(code(post_kill(&w, &who, r#"{"scope":"all","flatten":false}"#).await), StatusCode::FORBIDDEN);
        assert_eq!(code(post_resume(&w, &who, r#"{"all":true}"#).await), StatusCode::FORBIDDEN);
        assert_eq!(code(status(State(w.state.clone()), Extension(who)).await), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn trader_cannot_resume_an_admin_kill() {
        let w = world().await;
        let pf = t::portfolio(&w.pool).await;
        let admin = person(&w, "admin", None).await;
        let trader = person(&w, "trader", Some(pf)).await;
        let _ = post_kill(&w, &admin, r#"{"scope":"all","flatten":false}"#).await.unwrap();
        let body = format!(r#"{{"portfolio_id":"{pf}"}}"#);
        assert_eq!(code(post_resume(&w, &trader, &body).await), StatusCode::FORBIDDEN);
        assert_eq!(pf_state(&w, pf).await.0, "HALTED");
    }
}
