//! Margin at a venue that trades on margin (perpetuals).
//! The OMS shows it next to the ticket and checks an order against it before sending.

use serde::Serialize;

/// Cross or isolated margin on one position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarginMode {
    /// The position draws on the whole account's collateral.
    Cross,
    /// The position has its own margin and is liquidated alone.
    Isolated,
}

/// A position's leverage setting at the venue.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Leverage {
    pub value: f64,
    pub mode: MarginMode,
}

/// The account's margin, in `currency`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VenueMargin {
    pub currency: String,
    /// Collateral plus unrealized P&L.
    pub account_value: f64,
    /// Initial margin held by open positions.
    pub margin_used: f64,
    /// Below this account value, positions are liquidated.
    pub maintenance_margin: f64,
    /// What the account can withdraw or use for new positions.
    pub available: f64,
    /// Sum of the positions' notional value.
    pub position_notional: f64,
    pub positions: Vec<PositionMargin>,
}

/// One open position at the venue.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PositionMargin {
    /// The broker's symbol.
    pub symbol: String,
    /// Signed: negative is short.
    pub quantity: f64,
    pub entry_price: Option<f64>,
    pub leverage: Leverage,
    pub liquidation_price: Option<f64>,
    pub margin_used: f64,
    pub unrealized_pnl: f64,
}

/// How much of one symbol the account can trade now.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OrderCapacity {
    pub symbol: String,
    pub leverage: Leverage,
    /// The largest buy the free margin allows, in units.
    pub max_buy: f64,
    /// The largest sell the free margin allows, in units.
    pub max_sell: f64,
    pub mark_price: Option<f64>,
}

impl OrderCapacity {
    /// The largest order on `side` ("buy" or "sell").
    pub fn max_for(&self, side: &str) -> f64 {
        if side.eq_ignore_ascii_case("sell") {
            self.max_sell
        } else {
            self.max_buy
        }
    }
}
