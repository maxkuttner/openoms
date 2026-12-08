//! Portfolio-wide risk data: trading state, limits and halted people.
//! Plain reads and writes. The rules live in `crates/risk`.

use risk::{PortfolioLimits, TradingState};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// The state, limits and base currency of one portfolio.
#[derive(Clone, Debug, PartialEq)]
pub struct PortfolioRisk {
    pub state: TradingState,
    pub limits: PortfolioLimits,
    pub base_currency: Option<String>,
}

impl Default for PortfolioRisk {
    fn default() -> Self {
        Self { state: TradingState::Active, limits: PortfolioLimits::default(), base_currency: None }
    }
}

pub fn parse_state(value: &str) -> Result<TradingState, sqlx::Error> {
    match value {
        "ACTIVE" => Ok(TradingState::Active),
        "REDUCING" => Ok(TradingState::Reducing),
        "HALTED" => Ok(TradingState::Halted),
        other => Err(sqlx::Error::ColumnDecode {
            index: "trading_state".into(),
            source: format!("unknown trading_state: {other}").into(),
        }),
    }
}

pub fn state_str(state: TradingState) -> &'static str {
    match state {
        TradingState::Active => "ACTIVE",
        TradingState::Reducing => "REDUCING",
        TradingState::Halted => "HALTED",
    }
}

/// Read the portfolio row and its limit row. No limit row means no limits.
pub async fn load(conn: &mut PgConnection, portfolio_id: Uuid) -> Result<PortfolioRisk, sqlx::Error> {
    let row = sqlx::query(
        "SELECT p.trading_state, p.base_currency, \
                l.max_daily_loss::float8 AS max_daily_loss, \
                l.max_gross_exposure::float8 AS max_gross_exposure, \
                l.max_net_exposure::float8 AS max_net_exposure, \
                l.max_open_orders \
         FROM portfolio p LEFT JOIN portfolio_limit l ON l.portfolio_id = p.id \
         WHERE p.id = $1",
    )
    .bind(portfolio_id)
    .fetch_one(&mut *conn)
    .await?;
    let max_open: Option<i32> = row.get("max_open_orders");
    Ok(PortfolioRisk {
        state: parse_state(&row.get::<String, _>("trading_state"))?,
        limits: PortfolioLimits {
            max_daily_loss: row.get("max_daily_loss"),
            max_gross_exposure: row.get("max_gross_exposure"),
            max_net_exposure: row.get("max_net_exposure"),
            max_open_orders: max_open.and_then(|n| u32::try_from(n).ok()),
        },
        base_currency: row.get("base_currency"),
    })
}

/// Store a state. `scope` says who set it. `Active` has no scope.
pub async fn set_state(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    state: TradingState,
    scope: Option<&str>,
) -> Result<(), sqlx::Error> {
    let scope = if state == TradingState::Active { None } else { scope };
    sqlx::query("UPDATE portfolio SET trading_state = $2, state_scope = $3 WHERE id = $1")
        .bind(portfolio_id)
        .bind(state_str(state))
        .bind(scope)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// True when the person has a halt row.
pub async fn principal_halted(conn: &mut PgConnection, principal_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM principal_halt WHERE principal_id = $1)")
        .bind(principal_id)
        .fetch_one(&mut *conn)
        .await
}
