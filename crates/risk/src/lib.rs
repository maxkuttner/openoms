//! Pure pre-trade risk rules used by the OMS. No I/O, no clock, no storage: callers own rate windows,
//! reservations, and persistence.

pub mod compliance;
pub mod options;
mod evaluate;
mod types;

pub use evaluate::{
    daily_loss_breached, evaluate, evaluate_portfolio, require_prices, resolve_limits,
};
pub use types::{
    BreachAction, Exposure, Limits, OrderInput, PortfolioInput, PortfolioLimits, PositionNotional,
    Reject, RiskInput, Side, TradingState, Valuation, VenueRules, USD_LIKE,
};

#[cfg(test)]
mod tests;
