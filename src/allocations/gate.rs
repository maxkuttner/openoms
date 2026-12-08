//! Placement of a block order: the plan is checked, the caller is authorized,
//! and each child's planned share goes through the risk gate.

use axum::http::StatusCode;
use sqlx::{query_scalar, PgConnection, PgPool};
use uuid::Uuid;

use super::split::{split_qty, to_units, validate_plan, Leg, Mode};
use crate::access_grants::GrantKey;
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::risk::RiskRejection;
use crate::domain::orders::state::OrderType;
use crate::handlers::{forbidden, internal, AllocationRequest, ApiError};
use crate::order_entry::{risk_gate, GateFacts, Origin, Verdict};
use crate::risk_engine::RiskCheckError;

/// A validated plan, ready to store.
#[derive(Debug, Clone)]
pub(crate) struct Block {
    pub mode: Mode,
    pub legs: Vec<Leg>,
}

fn unprocessable(message: impl Into<String>) -> ApiError {
    ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: message.into() }
}

/// Read the plan of a request and validate it against the order quantity.
pub(crate) fn parse(req: &AllocationRequest, staging: Uuid, quantity: f64) -> Result<Block, ApiError> {
    let mode = Mode::parse(&req.mode).ok_or_else(|| unprocessable(format!("unknown allocation mode: {}", req.mode)))?;
    let legs: Vec<Leg> = req
        .legs
        .iter()
        .map(|l| Leg { portfolio_id: l.portfolio_id, weight: l.weight, residual: l.residual.unwrap_or(false) })
        .collect();
    if legs.iter().any(|l| l.portfolio_id == staging) {
        return Err(unprocessable("a leg cannot be the portfolio of the block"));
    }
    validate_plan(mode, quantity, &legs).map_err(|e| unprocessable(e.to_string()))?;
    Ok(Block { mode, legs })
}

/// A block is a plain market or limit order from the API. Nothing else.
pub(crate) fn refuse_unsupported(origin: &Origin, order_type: OrderType, strategy: bool, grouped: bool) -> Result<(), ApiError> {
    if !matches!(origin, Origin::Api) || strategy {
        return Err(unprocessable("a block order can only come from the API or the web, not from FIX, a strategy or a flatten"));
    }
    if grouped {
        return Err(unprocessable("a block order cannot be part of a bracket or OCO"));
    }
    if !matches!(order_type, OrderType::Market | OrderType::Limit) {
        return Err(unprocessable("a block order must be a market or limit order"));
    }
    Ok(())
}

/// The caller may allocate from the staging portfolio and trade in every child.
pub(crate) async fn authorize(pool: &PgPool, auth: &AuthContext, staging: Uuid, block: &Block) -> Result<(), ApiError> {
    let fail = |e| internal("failed to check allocation access", e);
    let can_allocate: bool = query_scalar(
        "SELECT EXISTS (SELECT 1 FROM portfolio_access WHERE principal_id = $1 AND portfolio_id = $2 AND can_allocate = true)",
    )
    .bind(auth.principal_id)
    .bind(staging)
    .fetch_one(pool)
    .await
    .map_err(fail)?;
    if !can_allocate {
        return Err(forbidden());
    }
    authz::require_grant(pool, auth, GrantKey::Allocate).await?;
    for leg in &block.legs {
        authz::check(pool, auth.principal_id, Permission::OrdersCreate, leg.portfolio_id)
            .await
            .map_err(fail)?
            .map_err(|d| d.into_api("unauthorized"))?;
    }
    Ok(())
}

/// Run each child's share through `risk_gate` (risk limits, then compliance).
/// The first refusal ends the check and names the child. A child that would be held also refuses.
///
/// The staging portfolio is gated by the caller with the full quantity: its own book, not the children's.
/// A child is checked against its own book only. Shares of other open blocks are not counted.
/// Children are checked in id order, so two blocks with the same children take locks in the same order.
pub(crate) async fn check_children<'a>(
    tx: &mut PgConnection,
    state: &AppState,
    auth: &AuthContext,
    origin: &Origin,
    cmd: &SubmitOrder,
    block: &Block,
    lot: Option<f64>,
    facts: impl Fn() -> GateFacts<'a>,
) -> Result<(), RiskCheckError> {
    let plan_error = |e: String| RiskCheckError::Rejected(RiskRejection { code: "allocation_plan".into(), message: e });
    let shares = split_qty(cmd.quantity, lot, &block.legs).map_err(|e| plan_error(e.to_string()))?;
    let mut children: Vec<(Uuid, f64)> =
        block.legs.iter().zip(shares).filter(|(_, q)| to_units(*q) > 0).map(|(l, q)| (l.portfolio_id, q)).collect();
    children.sort_by_key(|c| c.0);
    for (child, share) in children {
        let code: String = query_scalar("SELECT code FROM portfolio WHERE id = $1")
            .bind(child)
            .fetch_optional(&mut *tx)
            .await
            .map_err(RiskCheckError::Data)?
            .ok_or_else(|| plan_error(format!("child portfolio {child} does not exist")))?;
        let refuse = |code_: &str, message: String| RiskCheckError::Rejected(RiskRejection { code: code_.into(), message: format!("child {code}: {message}") });
        if state.strategies().by_portfolio_id(child).is_some() {
            return Err(refuse("allocation_child", "a strategy portfolio cannot be a child".into()));
        }
        let child_cmd = SubmitOrder { portfolio_id: child.to_string(), quantity: share, ..cmd.clone() };
        match risk_gate(&mut *tx, state, auth, child, &child_cmd, origin, facts()).await {
            Ok(Verdict::Pass { .. }) => {}
            Ok(Verdict::Hold { .. }) => return Err(refuse("child_needs_approval", "child needs approval".into())),
            Err(RiskCheckError::Rejected(r)) => return Err(refuse(&r.code, r.message)),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::AllocationLegRequest;

    fn request(mode: &str, weights: &[f64]) -> AllocationRequest {
        AllocationRequest {
            mode: mode.into(),
            legs: weights.iter().map(|w| AllocationLegRequest { portfolio_id: Uuid::new_v4(), weight: *w, residual: None }).collect(),
        }
    }

    #[test]
    fn plan_request_parses_modes() {
        let staging = Uuid::new_v4();
        assert_eq!(parse(&request("fixed", &[4.0, 6.0]), staging, 10.0).unwrap().mode, Mode::Fixed);
        assert_eq!(parse(&request("percent", &[30.0, 70.0]), staging, 10.0).unwrap().mode, Mode::Percent);
        assert_eq!(parse(&request("weight", &[1.0, 3.0]), staging, 10.0).unwrap().mode, Mode::Weight);
        assert!(parse(&request("pro_rata", &[1.0]), staging, 10.0).is_err());
        assert!(parse(&request("fixed", &[4.0, 5.0]), staging, 10.0).is_err());
        assert!(parse(&request("weight", &[]), staging, 10.0).is_err());
        let mut own = request("weight", &[1.0]);
        own.legs[0].portfolio_id = staging;
        assert!(parse(&own, staging, 10.0).is_err());
    }

    #[test]
    fn only_a_plain_api_order_can_be_a_block() {
        let ok = |o: &Origin, t, s, g| refuse_unsupported(o, t, s, g).is_ok();
        assert!(ok(&Origin::Api, OrderType::Limit, false, false));
        assert!(ok(&Origin::Api, OrderType::Market, false, false));
        assert!(!ok(&Origin::Api, OrderType::Stop, false, false));
        assert!(!ok(&Origin::Api, OrderType::Limit, true, false));
        assert!(!ok(&Origin::Api, OrderType::Limit, false, true));
        assert!(!ok(&Origin::Fix { cl_ord_id: "x".into() }, OrderType::Limit, false, false));
        assert!(!ok(&Origin::Flatten, OrderType::Limit, false, false));
    }
}
