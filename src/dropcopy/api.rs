//! Admin routes for drop copy sessions. The caller adds the admin middleware,
//! which also asks MFA for every write.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

use super::store::{self, CreateError, DropCopy};
use crate::app_state::AppState;
use crate::handlers::{internal, ApiError};

pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/admin/drop-copy", get(list).post(create))
        .route("/admin/drop-copy/:code", axum::routing::patch(update).delete(remove))
        .route("/admin/drop-copy/:code/replay", axum::routing::post(replay))
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, message: message.into() }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DropCopyRow {
    pub code: String,
    pub sender_comp_id: String,
    pub target_comp_id: String,
    pub allowed_addresses: Vec<String>,
    /// Null: every portfolio.
    pub portfolio_ids: Option<Vec<Uuid>>,
    pub enabled: bool,
    /// A logon is open now.
    pub connected: bool,
    /// Reports waiting to be sent.
    pub queued: i64,
    pub oldest_queued_at: Option<DateTime<Utc>>,
}

fn row(d: DropCopy, backlog: &std::collections::HashMap<String, (i64, Option<DateTime<Utc>>)>, connected: bool) -> DropCopyRow {
    let (queued, oldest_queued_at) = backlog.get(&d.code).copied().unwrap_or((0, None));
    DropCopyRow {
        code: d.code,
        sender_comp_id: d.sender_comp_id,
        target_comp_id: d.target_comp_id,
        allowed_addresses: d.allowed_addresses,
        portfolio_ids: d.portfolio_ids,
        enabled: d.enabled,
        connected,
        queued,
        oldest_queued_at,
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateDropCopy {
    pub code: String,
    pub sender_comp_id: String,
    pub target_comp_id: String,
    #[serde(default)]
    pub allowed_addresses: Vec<String>,
    /// Omit for every portfolio; a list is never empty.
    pub portfolio_ids: Option<Vec<Uuid>>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateDropCopy {
    pub enabled: Option<bool>,
    pub allowed_addresses: Option<Vec<String>>,
    /// Omit to keep; null for every portfolio.
    #[serde(default, deserialize_with = "crate::limits_api::nullable")]
    #[schema(value_type = Option<Vec<Uuid>>)]
    pub portfolio_ids: Option<Option<Vec<Uuid>>>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DropCopyCreated {
    pub session: DropCopyRow,
    /// Shown once; only its hash is stored.
    pub password: String,
    pub sessions_logged_out: usize,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DropCopyChanged {
    pub session: Option<DropCopyRow>,
    pub sessions_logged_out: usize,
}

/// Letters, digits and `_ - .`, 1 to 32 characters: safe in a FIX header.
fn check_name(what: &str, v: &str) -> Result<(), ApiError> {
    let ok = !v.is_empty() && v.len() <= 32 && v.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c));
    if ok { Ok(()) } else { Err(bad(format!("{what} must be 1 to 32 letters, digits, '_', '-' or '.'"))) }
}

/// An IP address or a CIDR range; at most 32 entries.
fn check_addresses(list: &[String]) -> Result<(), ApiError> {
    let ok = |a: &str| match a.split_once('/') {
        None => a.parse::<std::net::IpAddr>().is_ok(),
        Some((ip, bits)) => match (ip.parse::<std::net::IpAddr>(), bits.parse::<u8>()) {
            (Ok(std::net::IpAddr::V4(_)), Ok(b)) => b <= 32,
            (Ok(std::net::IpAddr::V6(_)), Ok(b)) => b <= 128,
            _ => false,
        },
    };
    if list.len() > 32 {
        return Err(bad("allowed_addresses has more than 32 entries"));
    }
    match list.iter().find(|a| !ok(a)) {
        Some(a) => Err(bad(format!("allowed_addresses: {a:?} is not an IP address or CIDR range"))),
        None => Ok(()),
    }
}

/// A portfolio list is not empty and names portfolios that exist.
async fn check_portfolios(state: &AppState, ids: &[Uuid]) -> Result<(), ApiError> {
    if ids.is_empty() {
        return Err(bad("portfolio_ids is empty: omit it for every portfolio"));
    }
    let found: i64 = sqlx::query_scalar("SELECT count(*) FROM portfolio WHERE id = ANY($1)")
        .bind(ids)
        .fetch_one(state.pool())
        .await
        .map_err(|e| internal("failed to check portfolios", e))?;
    let distinct = ids.iter().collect::<std::collections::HashSet<_>>().len() as i64;
    if found == distinct { Ok(()) } else { Err(bad("portfolio_ids names a portfolio that does not exist")) }
}

/// 32 URL-safe characters from 24 random bytes.
fn new_password() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let mut raw = [0u8; 24];
    raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[16..].copy_from_slice(&Uuid::new_v4().as_bytes()[..8]);
    URL_SAFE_NO_PAD.encode(raw)
}

/// Restart the acceptor so it serves the sessions as stored now.
async fn restart(state: &AppState) -> Result<usize, ApiError> {
    state.strategies().reload(state.pool()).await.map_err(|e| internal("failed to reload the sessions", e))?;
    let s = state.clone();
    tokio::task::spawn_blocking(move || s.fix_sessions().restart(&s))
        .await
        .map_err(|e| internal("restart task failed", e))?
        .map_err(|e| ApiError { status: StatusCode::INTERNAL_SERVER_ERROR, message: format!("FIX acceptor did not start: {e}") })
}

pub(crate) async fn rows(state: &AppState, sessions: Vec<DropCopy>) -> Result<Vec<DropCopyRow>, ApiError> {
    let backlog = store::backlog(state.pool()).await.map_err(|e| internal("failed to read the backlog", e))?;
    Ok(sessions
        .into_iter()
        .map(|d| {
            let connected = state.fix_sessions().is_drop_copy_live(&d.code);
            row(d, &backlog, connected)
        })
        .collect())
}

/// Drop copy sessions with their backlog
#[utoipa::path(
    get, path = "/admin/drop-copy", tag = "admin",
    responses((status = 200, description = "Every session", body = [DropCopyRow])),
    security(("bearer_token" = []))
)]
pub async fn list(State(state): State<AppState>) -> Result<Json<Vec<DropCopyRow>>, ApiError> {
    let sessions = store::list(state.pool()).await.map_err(|e| internal("failed to list drop copy sessions", e))?;
    rows(&state, sessions).await.map(Json)
}

/// Add a drop copy session
#[utoipa::path(
    post, path = "/admin/drop-copy", tag = "admin",
    request_body = CreateDropCopy,
    responses(
        (status = 201, description = "Created; the password is shown once", body = DropCopyCreated),
        (status = 400, description = "A name or a portfolio list is invalid"),
        (status = 409, description = "Code or CompIDs already used, by a strategy too"),
    ),
    security(("bearer_token" = []))
)]
pub async fn create(
    State(state): State<AppState>,
    Json(p): Json<CreateDropCopy>,
) -> Result<(StatusCode, Json<DropCopyCreated>), ApiError> {
    check_name("code", &p.code)?;
    check_name("sender_comp_id", &p.sender_comp_id)?;
    check_name("target_comp_id", &p.target_comp_id)?;
    check_addresses(&p.allowed_addresses)?;
    if let Some(ids) = &p.portfolio_ids {
        check_portfolios(&state, ids).await?;
    }
    info!(code = %p.code, "admin create drop copy session");
    let password = new_password();
    let made = store::create(state.pool(), &p.code, &p.sender_comp_id, &p.target_comp_id, &password, &p.allowed_addresses, p.portfolio_ids.as_deref())
        .await
        .map_err(|e| match e {
            CreateError::Taken(why) => ApiError { status: StatusCode::CONFLICT, message: why.into() },
            CreateError::Db(e) => internal("failed to create the session", e),
        })?;
    let sessions_logged_out = restart(&state).await?;
    let session = rows(&state, vec![made]).await?.remove(0);
    Ok((StatusCode::CREATED, Json(DropCopyCreated { session, password, sessions_logged_out })))
}

/// Change a drop copy session; disabling clears its queue
#[utoipa::path(
    patch, path = "/admin/drop-copy/{code}", tag = "admin",
    params(("code" = String, Path, description = "Session code")),
    request_body = UpdateDropCopy,
    responses(
        (status = 200, description = "Changed", body = DropCopyChanged),
        (status = 400, description = "A portfolio list is invalid"),
        (status = 404, description = "Not found"),
    ),
    security(("bearer_token" = []))
)]
pub async fn update(
    State(state): State<AppState>,
    Path(code): Path<String>,
    Json(p): Json<UpdateDropCopy>,
) -> Result<Json<DropCopyChanged>, ApiError> {
    check_addresses(p.allowed_addresses.as_deref().unwrap_or_default())?;
    if let Some(Some(ids)) = &p.portfolio_ids {
        check_portfolios(&state, ids).await?;
    }
    info!(%code, "admin update drop copy session");
    let changed = store::update(
        state.pool(),
        &code,
        p.enabled,
        p.allowed_addresses.as_deref(),
        p.portfolio_ids.as_ref().map(|o| o.as_deref()),
    )
    .await
    .map_err(|e| internal("failed to update the session", e))?
    .ok_or_else(|| ApiError { status: StatusCode::NOT_FOUND, message: "drop copy session not found".into() })?;
    let sessions_logged_out = if changed.session_changed { restart(&state).await? } else { 0 };
    let session = rows(&state, vec![changed.session]).await?.pop();
    Ok(Json(DropCopyChanged { session, sessions_logged_out }))
}

/// Delete a drop copy session and its queue
#[utoipa::path(
    delete, path = "/admin/drop-copy/{code}", tag = "admin",
    params(("code" = String, Path, description = "Session code")),
    responses((status = 200, description = "Deleted", body = DropCopyChanged), (status = 404, description = "Not found")),
    security(("bearer_token" = []))
)]
pub async fn remove(State(state): State<AppState>, Path(code): Path<String>) -> Result<Json<DropCopyChanged>, ApiError> {
    info!(%code, "admin delete drop copy session");
    if !store::delete(state.pool(), &code).await.map_err(|e| internal("failed to delete the session", e))? {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: "drop copy session not found".into() });
    }
    let sessions_logged_out = restart(&state).await?;
    Ok(Json(DropCopyChanged { session: None, sessions_logged_out }))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplayRange {
    /// Trade time, included.
    pub from: DateTime<Utc>,
    /// Trade time, excluded.
    pub to: DateTime<Utc>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Replayed {
    /// Rows put in the queue. A row that was queued already is not counted.
    pub queued: i64,
}

/// Queue the executions of a time range again
///
/// Puts every execution event with a trade time in `[from, to)` back in the
/// session's queue and sends them if it is logged on. The downstream
/// de-duplicates on `ExecID`.
#[utoipa::path(
    post, path = "/admin/drop-copy/{code}/replay", tag = "admin",
    params(("code" = String, Path, description = "Session code")),
    request_body = ReplayRange,
    responses(
        (status = 200, description = "Queued", body = Replayed),
        (status = 404, description = "Not found"),
        (status = 409, description = "The session is disabled"),
        (status = 422, description = "More than 100000 rows match"),
    ),
    security(("bearer_token" = []))
)]
pub async fn replay(State(state): State<AppState>, Path(code): Path<String>, Json(p): Json<ReplayRange>) -> Result<Json<Replayed>, ApiError> {
    use store::RequeueError;
    if p.to <= p.from {
        return Err(bad("to must be after from"));
    }
    info!(%code, from = %p.from, to = %p.to, "admin replay drop copy range");
    let queued = store::requeue(state.pool(), &code, p.from, p.to, store::MAX_REQUEUE).await.map_err(|e| match e {
        RequeueError::NotFound => ApiError { status: StatusCode::NOT_FOUND, message: "drop copy session not found".into() },
        RequeueError::Disabled => ApiError { status: StatusCode::CONFLICT, message: "the session is disabled".into() },
        RequeueError::TooMany(cap) => ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: format!("more than {cap} rows match; use a shorter range") },
        RequeueError::Db(e) => internal("failed to queue the range", e),
    })?;
    let s = state.clone();
    tokio::spawn(async move { super::send::replay(&s, &code).await });
    Ok(Json(Replayed { queued }))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::strategies::test_support::{dev_pool, portfolio, state, user};

    #[test]
    fn a_password_is_32_url_safe_characters() {
        let p = new_password();
        assert_eq!(p.len(), 32);
        assert!(p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(p, new_password());
    }

    #[test]
    fn addresses_are_ips_or_cidr_ranges_up_to_32() {
        let v = |a: &[&str]| check_addresses(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(v(&["10.0.0.1", "10.0.0.0/8", "::1", "fd00::/8"]).is_ok());
        for bad in ["host", "10.0.0.1/33", "10.0.0.0/x", "fd00::/129", ""] {
            assert!(v(&[bad]).is_err(), "{bad:?}");
        }
        assert!(v(&vec!["10.0.0.1"; 33]).is_err());
    }

    #[test]
    fn names_use_a_safe_charset() {
        assert!(check_name("x", "CLIENT_1.a-b").is_ok());
        for bad in ["", "a b", "a|b", "a\u{1}b", "é", &"x".repeat(33)] {
            assert!(check_name("x", bad).is_err(), "{bad:?}");
        }
    }

    /// Send as `who` (a session with the given MFA state); returns status and body.
    async fn call(
        app: &Router,
        state: &AppState,
        token: &str,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let cookie = crate::sessions::cookie_name(&state.session_config.cookie_policy);
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", format!("{cookie}={token}"))
            .header("content-type", "application/json")
            .header("origin", ORIGIN)
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    async fn session_for(pool: &sqlx::PgPool, admin: bool, mfa: bool) -> String {
        let id = user(pool, "trader", "ACTIVE").await;
        if admin {
            sqlx::query("INSERT INTO principal_admin (principal_id, granted_by) VALUES ($1, 'test')").bind(id).execute(pool).await.unwrap();
        }
        let ttl = crate::sessions::SessionTtl::default();
        crate::sessions::create_session(pool, id, crate::sessions::AuthMethod::Local, mfa, &ttl, None).await.unwrap().plaintext
    }

    const ORIGIN: &str = "http://localhost:3001";

    /// A state whose public URL lets session writes through the origin check.
    fn web_state(pool: sqlx::PgPool) -> AppState {
        let mut s = state(pool);
        s.session_config.public_base_url = Some(ORIGIN.into());
        s
    }

    fn app(state: &AppState) -> Router {
        admin_routes()
            .layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::admin_middleware))
            .with_state(state.clone())
    }

    fn body(code: &str) -> serde_json::Value {
        serde_json::json!({ "code": code, "sender_comp_id": code, "target_comp_id": "OMS" })
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn drop_copy_admin_routes_need_admin_and_mfa() {
        let pool = dev_pool().await;
        let state = web_state(pool.clone());
        let app = app(&state);
        let code = format!("dc-{}", &Uuid::new_v4().simple().to_string()[..12]);

        let plain = session_for(&pool, false, true).await;
        for (m, p) in [("GET", "/admin/drop-copy".to_string()), ("POST", "/admin/drop-copy".into()), ("DELETE", format!("/admin/drop-copy/{code}"))] {
            let (s, _) = call(&app, &state, &plain, m, &p, body(&code)).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "non-admin {m}");
        }
        let no_mfa = session_for(&pool, true, false).await;
        let (s, _) = call(&app, &state, &no_mfa, "GET", "/admin/drop-copy", serde_json::Value::Null).await;
        assert_eq!(s, StatusCode::OK, "reads need no MFA");
        let (s, v) = call(&app, &state, &no_mfa, "POST", "/admin/drop-copy", body(&code)).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(v.to_string().contains("mfa_required"), "{v}");

        let admin = session_for(&pool, true, true).await;
        // One portfolio, so other tests' orders do not land in this queue.
        let mut mine = body(&code);
        mine["portfolio_ids"] = serde_json::json!([portfolio(&pool).await]);
        let (s, v) = call(&app, &state, &admin, "POST", "/admin/drop-copy", mine).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        assert_eq!(v["password"].as_str().unwrap().len(), 32);
        assert_eq!(v["session"]["queued"], 0);
        let (s, v) = call(&app, &state, &admin, "GET", "/admin/drop-copy", serde_json::Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert!(v.as_array().unwrap().iter().any(|r| r["code"] == code.as_str()));
        let (s, _) = call(&app, &state, &admin, "POST", "/admin/drop-copy", body(&code)).await;
        assert_eq!(s, StatusCode::CONFLICT);
        let (s, v) = call(&app, &state, &admin, "PATCH", &format!("/admin/drop-copy/{code}"), serde_json::json!({ "enabled": false })).await;
        assert_eq!((s, &v["session"]["enabled"]), (StatusCode::OK, &serde_json::json!(false)));
        let (s, _) = call(&app, &state, &admin, "DELETE", &format!("/admin/drop-copy/{code}"), serde_json::Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(&app, &state, &admin, "DELETE", &format!("/admin/drop-copy/{code}"), serde_json::Value::Null).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn the_replay_route_queues_a_range_once() {
        use crate::dropcopy::test_support::{event, order, queued, session};
        let pool = dev_pool().await;
        let state = web_state(pool.clone());
        let app = app(&state);
        let admin = session_for(&pool, true, true).await;
        let p = portfolio(&pool).await;
        let d = session(&pool, &[p], &[]).await;
        let o = order(&pool, p, "API").await;
        event(&pool, o, 1, "order_routed", serde_json::json!({})).await;
        sqlx::query("DELETE FROM drop_copy_queue WHERE drop_copy_code = $1").bind(&d.code).execute(&pool).await.unwrap();
        let path = format!("/admin/drop-copy/{}/replay", d.code);
        let range = serde_json::json!({
            "from": (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
            "to": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        });
        let (s, v) = call(&app, &state, &admin, "POST", &path, range.clone()).await;
        assert_eq!((s, &v["queued"]), (StatusCode::OK, &serde_json::json!(1)), "{v}");
        let (_, v) = call(&app, &state, &admin, "POST", &path, range.clone()).await;
        assert_eq!(v["queued"], 0);
        assert_eq!(queued(&pool, &d.code).await.len(), 1);
        let backwards = serde_json::json!({ "from": range["to"], "to": range["from"] });
        assert_eq!(call(&app, &state, &admin, "POST", &path, backwards).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, &state, &admin, "POST", "/admin/drop-copy/nope/replay", range.clone()).await.0, StatusCode::NOT_FOUND);
        let no_mfa = session_for(&pool, true, false).await;
        assert_eq!(call(&app, &state, &no_mfa, "POST", &path, range.clone()).await.0, StatusCode::FORBIDDEN);
        sqlx::query("UPDATE drop_copy SET enabled = false WHERE code = $1").bind(&d.code).execute(&pool).await.unwrap();
        assert_eq!(call(&app, &state, &admin, "POST", &path, range).await.0, StatusCode::CONFLICT);
        store::delete(&pool, &d.code).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn an_empty_portfolio_list_is_400() {
        let pool = dev_pool().await;
        let state = web_state(pool.clone());
        let app = app(&state);
        let admin = session_for(&pool, true, true).await;
        let code = format!("dc-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let mut b = body(&code);
        b["portfolio_ids"] = serde_json::json!([]);
        let (s, _) = call(&app, &state, &admin, "POST", "/admin/drop-copy", b).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _) = call(&app, &state, &admin, "PATCH", "/admin/drop-copy/x", serde_json::json!({ "portfolio_ids": [] })).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    #[ignore = "needs a throwaway Postgres"]
    async fn an_unknown_portfolio_id_is_400() {
        let pool = dev_pool().await;
        let state = web_state(pool.clone());
        let app = app(&state);
        let admin = session_for(&pool, true, true).await;
        let code = format!("dc-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let known = portfolio(&pool).await;
        let mut b = body(&code);
        b["portfolio_ids"] = serde_json::json!([known, Uuid::new_v4()]);
        let (s, _) = call(&app, &state, &admin, "POST", "/admin/drop-copy", b).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let mut bad_name = body("bad name");
        bad_name["sender_comp_id"] = "a|b".into();
        let (s, _) = call(&app, &state, &admin, "POST", "/admin/drop-copy", bad_name).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
}
