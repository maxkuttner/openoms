//! `GET /portfolios/{id}/margin`: the venue's margin for a portfolio's account,
//! and what one instrument can be traded for. The ticket shows it on a margin venue.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use sqlx::Row;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::handlers::{internal, ApiError};

/// The longest the page waits for the venue.
const VENUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(serde::Deserialize, utoipa::IntoParams)]
pub struct MarginQuery {
    /// An account of the portfolio, as `GET /portfolios/{id}/venues` lists it.
    pub account_id: Uuid,
    /// Also return what this instrument can be traded for.
    pub instrument_id: Option<String>,
}

/// The venue's margin. Both parts are null on a venue without a margin account.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct MarginView {
    pub account: Option<AccountMargin>,
    pub instrument: Option<InstrumentMargin>,
}

/// The venue account's margin, in `currency`. The account may serve several portfolios.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountMargin {
    pub currency: String,
    /// Collateral plus unrealized P&L.
    pub account_value: f64,
    /// Initial margin held by open positions.
    pub margin_used: f64,
    /// Below this account value, positions are liquidated.
    pub maintenance_margin: f64,
    /// What the account can withdraw or use for new positions.
    pub available: f64,
    pub position_notional: f64,
    pub positions: Vec<PositionMarginView>,
}

/// One open position of the venue account.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct PositionMarginView {
    /// The broker's symbol.
    pub symbol: String,
    /// Signed: negative is short.
    pub quantity: f64,
    pub entry_price: Option<f64>,
    pub leverage: f64,
    /// `cross` or `isolated`.
    pub margin_mode: String,
    pub liquidation_price: Option<f64>,
    pub margin_used: f64,
    pub unrealized_pnl: f64,
}

/// What the account can trade of one instrument now.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct InstrumentMargin {
    /// The broker's symbol.
    pub symbol: String,
    pub leverage: f64,
    /// `cross` or `isolated`.
    pub margin_mode: String,
    /// The largest buy the free margin allows, in units. Order entry refuses a larger one.
    pub max_buy: f64,
    /// The largest sell the free margin allows, in units.
    pub max_sell: f64,
    pub mark_price: Option<f64>,
}

fn mode(m: gateway::margin::MarginMode) -> String {
    match m {
        gateway::margin::MarginMode::Cross => "cross",
        gateway::margin::MarginMode::Isolated => "isolated",
    }
    .to_string()
}

fn account_view(m: gateway::margin::VenueMargin) -> AccountMargin {
    AccountMargin {
        currency: m.currency,
        account_value: m.account_value,
        margin_used: m.margin_used,
        maintenance_margin: m.maintenance_margin,
        available: m.available,
        position_notional: m.position_notional,
        positions: m
            .positions
            .into_iter()
            .map(|p| PositionMarginView {
                symbol: p.symbol,
                quantity: p.quantity,
                entry_price: p.entry_price,
                leverage: p.leverage.value,
                margin_mode: mode(p.leverage.mode),
                liquidation_price: p.liquidation_price,
                margin_used: p.margin_used,
                unrealized_pnl: p.unrealized_pnl,
            })
            .collect(),
    }
}

fn instrument_view(c: gateway::margin::OrderCapacity) -> InstrumentMargin {
    InstrumentMargin {
        symbol: c.symbol,
        leverage: c.leverage.value,
        margin_mode: mode(c.leverage.mode),
        max_buy: c.max_buy,
        max_sell: c.max_sell,
        mark_price: c.mark_price,
    }
}

fn venue_error(err: impl std::fmt::Display) -> ApiError {
    ApiError { status: StatusCode::BAD_GATEWAY, message: format!("the venue gave no margin: {err}") }
}

async fn ask<T>(
    call: impl std::future::Future<Output = Result<Option<T>, gateway::adapter::BrokerError>>,
) -> Result<Option<T>, ApiError> {
    match tokio::time::timeout(VENUE_TIMEOUT, call).await {
        Ok(answer) => answer.map_err(venue_error),
        Err(_) => Err(venue_error("no answer in time")),
    }
}

/// The venue's margin for one of the portfolio's accounts
#[utoipa::path(
    get, path = "/portfolios/{id}/margin", tag = "orders",
    params(("id" = Uuid, Path, description = "Portfolio ID"), MarginQuery),
    responses(
        (status = 200, description = "OK", body = MarginView),
        (status = 403, description = "No view grant for principal/portfolio"),
        (status = 404, description = "The account is not one of the portfolio's venues"),
        (status = 502, description = "The venue did not answer"),
    ),
    security(("bearer_token" = []))
)]
pub async fn get_portfolio_margin(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
    Query(query): Query<MarginQuery>,
) -> Result<Json<MarginView>, ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;
    let not_found = || ApiError { status: StatusCode::NOT_FOUND, message: "no such account on this portfolio".into() };

    // The account must be one of the portfolio's own, on a granted connection.
    let granted: Vec<String> = {
        let mut conn = state.pool().acquire().await.map_err(|e| internal("database error", e))?;
        crate::grants::store::active_for_portfolio(&mut conn, portfolio_id)
            .await
            .map_err(|e| internal("failed to load trading grants", e))?
            .into_iter()
            .map(|g| match g {
                crate::grants::Grant::Venue { connection, .. } => connection,
            })
            .collect()
    };
    let owned: Option<String> = sqlx::query_scalar(
        "SELECT broker_connection_code FROM account WHERE id = $1 AND portfolio_id = $2 AND status = 'ACTIVE'",
    )
    .bind(query.account_id)
    .bind(portfolio_id)
    .fetch_optional(state.pool())
    .await
    .map_err(|e| internal("failed to load the account", e))?;
    if !owned.is_some_and(|c| granted.contains(&c)) {
        return Err(not_found());
    }
    let route = crate::order_entry::account_route(state.pool(), query.account_id).await?;
    let Some(adapter) = state.registry().get(&route.broker_code, &route.environment) else {
        return Ok(Json(MarginView { account: None, instrument: None }));
    };

    let account = ask(adapter.margin(&route.external_account_ref)).await?;
    let instrument = match (&account, query.instrument_id.as_deref().and_then(|i| i.parse::<i64>().ok())) {
        (Some(_), Some(instrument_id)) => {
            let symbol: Option<String> = sqlx::query(
                "SELECT broker_symbol FROM broker_instrument WHERE instrument_id = $1 AND broker_code = $2 AND is_tradeable",
            )
            .bind(instrument_id)
            .bind(&route.broker_code)
            .fetch_optional(state.pool())
            .await
            .map_err(|e| internal("failed to load the broker symbol", e))?
            .map(|r| r.get("broker_symbol"));
            match symbol {
                Some(symbol) => ask(adapter.order_capacity(&route.external_account_ref, &symbol)).await?,
                None => None,
            }
        }
        _ => None,
    };
    Ok(Json(MarginView { account: account.map(account_view), instrument: instrument.map(instrument_view) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway::margin::{Leverage, MarginMode, OrderCapacity, PositionMargin, VenueMargin};

    #[test]
    fn the_view_names_the_margin_mode() {
        let lev = Leverage { value: 20.0, mode: MarginMode::Isolated };
        let view = account_view(VenueMargin {
            currency: "USDC".into(),
            account_value: 1000.0,
            margin_used: 50.0,
            maintenance_margin: 10.0,
            available: 950.0,
            position_notional: 1000.0,
            positions: vec![PositionMargin {
                symbol: "ETH".into(),
                quantity: -0.5,
                entry_price: Some(2000.0),
                leverage: lev,
                liquidation_price: Some(2400.0),
                margin_used: 50.0,
                unrealized_pnl: 0.0,
            }],
        });
        assert_eq!((view.positions[0].margin_mode.as_str(), view.positions[0].leverage), ("isolated", 20.0));
        let cap = instrument_view(OrderCapacity {
            symbol: "ETH".into(),
            leverage: Leverage { value: 3.0, mode: MarginMode::Cross },
            max_buy: 1.5,
            max_sell: 2.5,
            mark_price: None,
        });
        assert_eq!((cap.margin_mode.as_str(), cap.max_buy, cap.max_sell), ("cross", 1.5, 2.5));
    }
}
