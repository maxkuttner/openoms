//! Admin API for a broker connection's data plan: the setting (`auto` or a
//! plan id), the plans its connector declares, and the resolved entitlement
//! per product and venue with its source and age. See `data_plans`.

use std::collections::BTreeMap;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::admin::{map_db_error, AdminError};
use crate::app_state::AppState;
use crate::data_plans::{self, Evidence, AUTO};

/// The routes, for the admin router (which adds the admin layer).
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/broker-connections/:code/data-plan", get(get_data_plan).put(put_data_plan))
        .route("/admin/broker-connections/:code/data-plan/check", post(check_data_plan))
}

/// A plan a connector sells.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PlanRef {
    pub id: String,
    pub label: String,
}

/// What one connection may see of one venue, and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ResolvedEntitlement {
    pub product: String,
    pub venue: String,
    /// `realtime`, `delayed`, `other_market` or `none`.
    pub level: String,
    /// `detected`, `observed` or `manual`.
    pub source: String,
    pub plan: Option<String>,
    pub reason: String,
    pub checked_at: DateTime<Utc>,
    /// Under a manual plan: the newest detected or observed evidence for this
    /// venue, which may disagree with the plan. Null under `auto` (it is the
    /// line itself) or when there is none.
    pub evidence: Option<PlanEvidence>,
}

/// What detection or a feed last said about one venue.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PlanEvidence {
    /// `realtime`, `delayed`, `other_market` or `none`.
    pub level: String,
    /// `detected` or `observed`.
    pub source: String,
    pub plan: Option<String>,
    pub reason: String,
    pub checked_at: DateTime<Utc>,
}

/// A connection's data plan: the setting, its choices and what it resolves to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DataPlanView {
    /// `auto` or one of `plans`' ids.
    pub setting: String,
    pub plans: Vec<PlanRef>,
    /// Whether the connector can detect a plan (Re-check).
    pub can_detect: bool,
    pub resolved: Vec<ResolvedEntitlement>,
}

/// Body of `PUT .../data-plan`.
#[derive(Clone, Debug, Deserialize, utoipa::ToSchema)]
pub struct SetDataPlan {
    /// `auto` or a plan id the connector declares.
    pub plan: String,
}

/// The connection's broker code, setting and when it was set, or 404.
async fn connection(state: &AppState, code: &str) -> Result<(String, String, Option<DateTime<Utc>>), AdminError> {
    sqlx::query_as("SELECT broker_code, data_plan, data_plan_set_at FROM broker_connection WHERE code = $1")
        .bind(code)
        .fetch_optional(state.pool())
        .await
        .map_err(map_db_error)?
        .ok_or_else(|| AdminError::not_found("broker_connection"))
}

fn can_detect(broker_code: &str) -> bool {
    gateway::connectors::by_code(broker_code).is_some_and(data_plans::can_detect)
}

async fn view(state: &AppState, code: &str) -> Result<DataPlanView, AdminError> {
    let (broker_code, setting, set_at) = connection(state, code).await?;
    let (plans, own_product) = data_plans::plans_of(&broker_code);
    let mut by_key: BTreeMap<(String, String), Vec<Evidence>> = BTreeMap::new();
    for (product, venue, e) in data_plans::evidence_of(state.pool(), code).await.map_err(map_db_error)? {
        by_key.entry((product, venue)).or_default().push(e);
    }
    // A manual plan names venues the evidence may not.
    if let (Some(plan), Some(product)) = (plans.iter().find(|p| p.id == setting), own_product) {
        for (mics, _) in plan.grants {
            for mic in mics.iter() {
                by_key.entry((product.to_string(), mic.to_string())).or_default();
            }
        }
    }
    let resolved = by_key
        .into_iter()
        .filter(|((product, _), _)| setting == AUTO || own_product == Some(product.as_str()))
        .filter_map(|((product, venue), evidence)| {
            let e = data_plans::resolve(&setting, set_at, plans, &venue, &evidence)?;
            let newest = (setting != AUTO).then(|| evidence.iter().max_by_key(|e| e.at)).flatten();
            Some(ResolvedEntitlement {
                product,
                venue,
                level: e.level.as_str().into(),
                source: e.source.as_str().into(),
                plan: e.plan,
                reason: e.reason,
                checked_at: e.at,
                evidence: newest.map(|n| PlanEvidence {
                    level: n.level.as_str().into(),
                    source: n.source.as_str().into(),
                    plan: n.plan.clone(),
                    reason: n.reason.clone(),
                    checked_at: n.at,
                }),
            })
        })
        .collect();
    Ok(DataPlanView {
        setting,
        plans: plans.iter().map(|p| PlanRef { id: p.id.into(), label: p.label.into() }).collect(),
        can_detect: can_detect(&broker_code),
        resolved,
    })
}

/// A broker connection's data plan setting, its connector's plans, and what
/// it resolves to per product and venue.
#[utoipa::path(
    get, path = "/admin/broker-connections/{code}/data-plan", tag = "admin",
    params(("code" = String, Path, description = "Broker connection code")),
    responses(
        (status = 200, description = "The data plan", body = DataPlanView),
        (status = 404, description = "Not found"),
    ),
    security(("bearer_token" = []))
)]
pub async fn get_data_plan(State(state): State<AppState>, Path(code): Path<String>) -> Result<Json<DataPlanView>, AdminError> {
    Ok(Json(view(&state, &code).await?))
}

/// Set a broker connection's data plan: `auto` (detect and observe) or one of
/// its connector's plans.
#[utoipa::path(
    put, path = "/admin/broker-connections/{code}/data-plan", tag = "admin",
    params(("code" = String, Path, description = "Broker connection code")),
    request_body = SetDataPlan,
    responses(
        (status = 200, description = "The data plan after the change", body = DataPlanView),
        (status = 404, description = "Not found"),
        (status = 422, description = "Not a plan this connection's connector declares"),
    ),
    security(("bearer_token" = []))
)]
pub async fn put_data_plan(
    State(state): State<AppState>,
    Path(code): Path<String>,
    Json(body): Json<SetDataPlan>,
) -> Result<Json<DataPlanView>, AdminError> {
    let (broker_code, _, _) = connection(&state, &code).await?;
    let (plans, _) = data_plans::plans_of(&broker_code);
    if body.plan != AUTO && !plans.iter().any(|p| p.id == body.plan) {
        return Err(AdminError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("unknown data plan {}", body.plan)));
    }
    sqlx::query("UPDATE broker_connection SET data_plan = $2, data_plan_set_at = now(), updated_at = now() WHERE code = $1")
        .bind(&code)
        .bind(&body.plan)
        .execute(state.pool())
        .await
        .map_err(map_db_error)?;
    Ok(Json(view(&state, &code).await?))
}

/// Detect the connection's plan now (Re-check). On a failed check the stored
/// evidence is kept and the error returned.
#[utoipa::path(
    post, path = "/admin/broker-connections/{code}/data-plan/check", tag = "admin",
    params(("code" = String, Path, description = "Broker connection code")),
    responses(
        (status = 200, description = "The data plan after the check", body = DataPlanView),
        (status = 404, description = "Not found"),
        (status = 409, description = "This connection's connector cannot detect a plan"),
        (status = 502, description = "The check failed; stored evidence is unchanged"),
    ),
    security(("bearer_token" = []))
)]
pub async fn check_data_plan(State(state): State<AppState>, Path(code): Path<String>) -> Result<Json<DataPlanView>, AdminError> {
    let (broker_code, _, _) = connection(&state, &code).await?;
    if !can_detect(&broker_code) {
        return Err(AdminError::new(StatusCode::CONFLICT, "this connection's connector cannot detect its data plan"));
    }
    data_plans::run_detect(&state, &code).await.map_err(|e| AdminError::new(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(view(&state, &code).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz_schema_tests::migrated_db;
    use crate::groups_api::tests::state;
    use gateway::md::plans::{Level, Observation};

    async fn connection_row(pool: &sqlx::PgPool, code: &str, broker: &str) {
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')")
            .bind(code)
            .bind(broker)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn unknown_plan_is_refused() {
        let pool = migrated_db().await;
        let st = state(pool.clone());
        connection_row(&pool, "ALPACA-T", "ALPACA").await;
        let put = |plan: &str| put_data_plan(State(st.clone()), Path("ALPACA-T".into()), Json(SetDataPlan { plan: plan.into() }));

        assert_eq!(put("platinum").await.unwrap_err().status(), StatusCode::UNPROCESSABLE_ENTITY);
        let Json(v) = put("basic").await.unwrap();
        assert_eq!(v.setting, "basic");
        assert!(v.can_detect);
        assert_eq!(v.plans.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["basic", "algo_trader_plus"]);
        let xnas = v.resolved.iter().find(|r| r.venue == "XNAS").unwrap();
        assert_eq!((xnas.product.as_str(), xnas.level.as_str(), xnas.source.as_str()), ("ALPACA", "other_market", "manual"));
        let Json(v) = put("auto").await.unwrap();
        assert!(v.resolved.is_empty(), "auto with no evidence is unknown");
        let missing = put_data_plan(State(st.clone()), Path("NOPE".into()), Json(SetDataPlan { plan: "auto".into() }));
        assert_eq!(missing.await.unwrap_err().status(), StatusCode::NOT_FOUND);
    }

    /// A manual plan keeps showing what detection said, and its age is when it was set.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn manual_plan_shows_disagreeing_evidence() {
        let pool = migrated_db().await;
        let st = state(pool.clone());
        connection_row(&pool, "ALPACA-T", "ALPACA").await;
        let d = gateway::md::plans::Detected { plan: Some("algo_trader_plus"), grants: vec![("XNAS".into(), Level::Realtime)], reason: "SIP allowed".into() };
        data_plans::record_detected(&pool, "ALPACA-T", "ALPACA", &d).await.unwrap();

        let Json(auto) = get_data_plan(State(st.clone()), Path("ALPACA-T".into())).await.unwrap();
        assert_eq!(auto.resolved[0].evidence, None, "under auto the evidence is the line itself");

        let _ = put_data_plan(State(st.clone()), Path("ALPACA-T".into()), Json(SetDataPlan { plan: "basic".into() })).await.unwrap();
        let Json(v) = get_data_plan(State(st.clone()), Path("ALPACA-T".into())).await.unwrap();
        let xnas = v.resolved.iter().find(|r| r.venue == "XNAS").unwrap();
        assert_eq!((xnas.level.as_str(), xnas.source.as_str()), ("other_market", "manual"));
        let e = xnas.evidence.as_ref().expect("the detected plan still shows");
        assert_eq!((e.level.as_str(), e.source.as_str(), e.plan.as_deref()), ("realtime", "detected", Some("algo_trader_plus")));
        assert!(v.resolved.iter().find(|r| r.venue == "XNYS").unwrap().evidence.is_none(), "nothing detected there");

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let Json(again) = get_data_plan(State(st), Path("ALPACA-T".into())).await.unwrap();
        assert_eq!(again.resolved.iter().find(|r| r.venue == "XNAS").unwrap().checked_at, xnas.checked_at, "the age is when it was set");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn check_without_detect_is_409() {
        let pool = migrated_db().await;
        let st = state(pool.clone());
        connection_row(&pool, "IBKR_TWS-PAPER", "IBKR_TWS").await;
        let err = check_data_plan(State(st.clone()), Path("IBKR_TWS-PAPER".into())).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);

        // What IBKR observed still shows, under auto.
        let o = Observation { connection: "IBKR_TWS-PAPER".into(), product: "IBKR_TWS", venue: "XNAS".into(), level: Level::Delayed, reason: "delayed line".into(), at: Utc::now() };
        data_plans::flush(&pool, &gateway::md::plans::Observations::default(), vec![o]).await;
        let Json(v) = get_data_plan(State(st), Path("IBKR_TWS-PAPER".into())).await.unwrap();
        assert!(!v.can_detect && v.plans.is_empty());
        assert_eq!(v.resolved.len(), 1);
        assert_eq!((v.resolved[0].level.as_str(), v.resolved[0].source.as_str()), ("delayed", "observed"));
    }
}
