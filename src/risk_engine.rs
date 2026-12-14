//! Pre-trade risk engine.
//!
//! Layering (functional core, imperative shell):
//! - `domain::orders::risk`  — pure decision functions, no I/O
//! - `RiskDataProvider`      — port for sourcing risk config + exposure
//! - `PgRiskDataProvider`    — Postgres adapter; runs inside the caller's
//!                             transaction and locks the `risk_limits` row
//!                             (`FOR UPDATE`) so concurrent submits for the
//!                             same scope are serialized until commit.
//!
//! A scope with no `risk_limits` row has no limits configured and passes
//! unchecked (and is therefore also not serialized — harmless, since there
//! is nothing to enforce).

use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::risk::{
    check_trading_state, evaluate, Exposure, RiskLimits, RiskRejection, TradingState,
};
use crate::marks::MarkStore;
use crate::portfolio_risk::{self, PortfolioRisk};

/// The (portfolio, instrument) slice that limits and exposure are keyed by.
pub struct RiskScope<'a> {
    pub portfolio_id: Uuid,
    pub instrument_id: &'a str,
}

/// Risk configuration for one scope, as stored in `risk_limits`:
/// the trading-state gate plus the numeric limits.
pub struct RiskConfig {
    pub trading_state: TradingState,
    pub limits: RiskLimits,
}

/// One snapshot of a portfolio for the exposure limits. Money values are in
/// the portfolio base currency.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PortfolioExposure {
    /// Base-currency instruments with a position or working orders, plus the
    /// candidate instrument (always present, zero when it has none).
    pub positions: Vec<risk::PositionNotional>,
    /// Index of the candidate instrument in `positions`.
    pub candidate: usize,
    /// False when the candidate instrument is not in the base currency.
    pub candidate_in_base: bool,
    /// Working orders in the portfolio.
    pub open_orders: u32,
    /// An instrument with a position or working orders has no price.
    pub unpriced: bool,
    /// Fresh mark price of the candidate instrument, for orders without a limit price.
    pub candidate_price: Option<f64>,
}

#[derive(Debug)]
pub enum RiskCheckError {
    /// The order violates a configured limit or trading-state gate.
    Rejected(RiskRejection),
    /// Risk config/exposure could not be loaded; treat as an internal error.
    Data(sqlx::Error),
}

impl From<sqlx::Error> for RiskCheckError {
    fn from(err: sqlx::Error) -> Self {
        Self::Data(err)
    }
}

/// Port for sourcing the data the pure risk checks need.
/// Swap `PgRiskDataProvider` for a cached/projected implementation later
/// without touching the engine or `domain::orders::risk`.
#[allow(async_fn_in_trait)] // engine is generic over P, so Send leaks through the concrete type
pub trait RiskDataProvider {
    /// Risk config for the scope, or `None` if no limits are configured.
    async fn risk_config(&mut self, scope: &RiskScope<'_>) -> Result<Option<RiskConfig>, sqlx::Error>;

    /// Current signed exposure for the scope (buys positive, sells negative).
    async fn exposure(&mut self, scope: &RiskScope<'_>) -> Result<Exposure, sqlx::Error>;

    /// Serialize orders of one portfolio until the transaction ends.
    /// Lock order: this lock first, then any `risk_limits` row lock.
    async fn lock_portfolio(&mut self, portfolio_id: Uuid) -> Result<(), sqlx::Error>;

    /// State, limits and base currency of the portfolio.
    async fn portfolio_risk(&mut self, portfolio_id: Uuid) -> Result<PortfolioRisk, sqlx::Error>;

    /// One snapshot of the portfolio: positions, working orders and marks.
    /// `instrument_id` is the instrument of the new order.
    async fn portfolio_exposure(
        &mut self,
        portfolio_id: Uuid,
        instrument_id: &str,
    ) -> Result<PortfolioExposure, sqlx::Error>;
}

/// True when the order cuts the position and does not cross flat.
pub fn is_reducing(side: crate::domain::orders::state::OrderSide, quantity: f64, position_qty: f64) -> bool {
    let sign = match side {
        crate::domain::orders::state::OrderSide::Buy => 1.0,
        crate::domain::orders::state::OrderSide::Sell => -1.0,
    };
    position_qty * sign < 0.0 && quantity <= position_qty.abs()
}

/// True when the order path has a portfolio limit to check.
pub fn has_order_limits(l: &risk::PortfolioLimits) -> bool {
    l.max_open_orders.is_some() || l.max_gross_exposure.is_some() || l.max_net_exposure.is_some()
}

fn reject(code: &str, message: &str) -> RiskCheckError {
    RiskCheckError::Rejected(RiskRejection { code: code.into(), message: message.into() })
}

/// Check a new order against the portfolio limits (open orders, gross and net
/// exposure). `exposure` is the instrument position of the order.
/// A reducing order skips them: it cannot add exposure or work.
pub async fn check_portfolio_limits<P: RiskDataProvider>(
    provider: &mut P,
    portfolio_id: Uuid,
    cmd: &SubmitOrder,
    contract_size: f64,
    price: Option<f64>,
    portfolio: &PortfolioRisk,
    exposure: &Exposure,
) -> Result<(), RiskCheckError> {
    if !has_order_limits(&portfolio.limits) {
        return Ok(());
    }
    let sign = match cmd.side {
        crate::domain::orders::state::OrderSide::Buy => 1.0,
        crate::domain::orders::state::OrderSide::Sell => -1.0,
    };
    if is_reducing(cmd.side, cmd.quantity, exposure.position_qty) {
        return Ok(());
    }
    let snapshot = provider.portfolio_exposure(portfolio_id, &cmd.instrument_id).await?;

    // Money limits need a base currency and an instrument in it. No FX.
    let mut limits = portfolio.limits;
    if portfolio.base_currency.is_none() || !snapshot.candidate_in_base {
        limits.max_gross_exposure = None;
        limits.max_net_exposure = None;
    }
    let order_price = order_price(cmd, price).or(snapshot.candidate_price);
    if limits.max_gross_exposure.is_some() || limits.max_net_exposure.is_some() {
        if snapshot.unpriced || order_price.is_none() {
            return Err(reject("no_price_for_exposure", "a position or the order has no price"));
        }
    }
    // The price only sizes the order when a money limit is set.
    let notional = sign * cmd.quantity * contract_size * order_price.unwrap_or(1.0);
    risk::evaluate_portfolio(&risk::PortfolioInput {
        limits,
        positions: snapshot.positions,
        open_orders: snapshot.open_orders,
        candidate: Some((snapshot.candidate, notional)),
        candidate_reduces: is_reducing(cmd.side, cmd.quantity, exposure.position_qty),
    })
    .map_err(RiskCheckError::Rejected)
}

/// The price that values an order: its limit, else its stop, else the mark.
/// A stop is valued at its stop price, a stop-limit at its limit price.
/// The price band checks limit prices only, so a stop price is never banded
/// and a protective stop far from the market is allowed.
pub(crate) fn order_price(cmd: &SubmitOrder, mark: Option<f64>) -> Option<f64> {
    cmd.limit_price.or(cmd.stop_price).or(mark)
}

pub struct RiskEngine<P> {
    provider: P,
}

impl<P: RiskDataProvider> RiskEngine<P> {
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    /// Run all pre-trade checks for a submit command.
    /// `Ok(())` means the order may proceed; no configured limits means pass.
    /// `contract_size` is the instrument's notional multiplier (100 for options,
    /// 1 for equities/crypto). Quantity limits stay in native units (contracts),
    /// while notional limits see `qty * price * contract_size`.
    #[cfg(test)]
    pub async fn check_submit(
        &mut self,
        portfolio_id: Uuid,
        cmd: &SubmitOrder,
        contract_size: f64,
    ) -> Result<(), RiskCheckError> {
        self.check_submit_at(portfolio_id, cmd, contract_size, order_price(cmd, None)).await
    }

    /// `check_submit` valuing the order at `price` (a market order's mark, or a
    /// roll leg's, which carries no limit price of its own). `None` skips the
    /// notional checks, as for a market order without a price.
    pub async fn check_submit_at(
        &mut self,
        portfolio_id: Uuid,
        cmd: &SubmitOrder,
        contract_size: f64,
        price: Option<f64>,
    ) -> Result<(), RiskCheckError> {
        let scope = RiskScope {
            portfolio_id,
            instrument_id: &cmd.instrument_id,
        };

        let portfolio = self.provider.portfolio_risk(portfolio_id).await?;
        // Lock order: the portfolio lock, then the risk_limits row (a roll does the same).
        if has_order_limits(&portfolio.limits) {
            self.provider.lock_portfolio(portfolio_id).await?;
        }
        let config = self.provider.risk_config(&scope).await?;

        // No risk_limits row and an open portfolio without limits: nothing to enforce.
        if config.is_none()
            && portfolio.state == TradingState::Active
            && !has_order_limits(&portfolio.limits)
        {
            return Ok(());
        }

        let exposure = self.provider.exposure(&scope).await?;
        let side = match cmd.side {
            crate::domain::orders::state::OrderSide::Buy => risk::Side::Buy,
            crate::domain::orders::state::OrderSide::Sell => risk::Side::Sell,
        };

        // Portfolio state first, then its limits, then the instrument checks.
        let instrument_state = config.as_ref().map_or(TradingState::Active, |c| c.trading_state);
        let state = instrument_state.strictest(portfolio.state);
        check_trading_state(state, cmd.side, cmd.quantity, &exposure)
            .map_err(RiskCheckError::Rejected)?;
        check_portfolio_limits(&mut self.provider, portfolio_id, cmd, contract_size, price, &portfolio, &exposure)
            .await?;
        let Some(config) = config else {
            return Ok(());
        };

        // One pure evaluation covers the state gate and every numeric limit.
        // The multiplier stays separate from the price so it is applied once.
        // Market orders carry no limit price and intentionally skip notional
        // checks when no order valuation is supplied (documented in risk.rs).
        let input = risk::RiskInput {
            order: risk::OrderInput {
                side,
                quantity: cmd.quantity,
                limit_price: cmd.limit_price,
                multiplier: contract_size,
            },
            exposure,
            limits: config.limits,
            state,
            valuation: risk::Valuation {
                order_price: price,
                position_price: price,
                reference_price: None,
            },
        };
        evaluate(&input).map_err(RiskCheckError::Rejected)
    }
}

/// Postgres-backed provider. Borrows the caller's connection so the checks
/// run inside the same transaction as the subsequent `order_state` insert.
pub struct PgRiskDataProvider<'c> {
    conn: &'c mut PgConnection,
    marks: MarkStore,
    /// An order that the exposure reads skip (a stop that is being triggered).
    exclude_order: Option<Uuid>,
}

impl<'c> PgRiskDataProvider<'c> {
    /// No marks: every position counts as unpriced.
    #[cfg(test)]
    pub fn new(conn: &'c mut PgConnection) -> Self {
        Self { conn, marks: MarkStore::new(), exclude_order: None }
    }

    /// Price positions from `marks` (the latest mark, mid or last).
    pub fn with_marks(conn: &'c mut PgConnection, marks: MarkStore) -> Self {
        Self { conn, marks, exclude_order: None }
    }

    /// Leave this order out of working exposure and the open-order count.
    pub fn excluding(mut self, order_id: Option<Uuid>) -> Self {
        self.exclude_order = order_id;
        self
    }
}

impl RiskDataProvider for PgRiskDataProvider<'_> {
    async fn risk_config(&mut self, scope: &RiskScope<'_>) -> Result<Option<RiskConfig>, sqlx::Error> {
        // FOR UPDATE closes the check-then-insert race: concurrent submits on
        // the same scope block here until the holding transaction commits, so
        // the exposure read below always sees the winner's inserted order.
        let row = sqlx::query(
             "SELECT trading_state, \
                    max_order_quantity::double precision    AS max_order_quantity, \
                    max_order_notional::double precision    AS max_order_notional, \
                    max_position_quantity::double precision AS max_position_quantity, \
                    max_position_notional::double precision AS max_position_notional \
             FROM risk_limits \
             WHERE portfolio_id = $1 AND instrument_id = $2 \
             FOR UPDATE",
        )
        .bind(scope.portfolio_id)
        .bind(scope.instrument_id)
        .fetch_optional(&mut *self.conn)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        Ok(Some(RiskConfig {
            trading_state: parse_trading_state(row.get::<String, _>("trading_state"))?,
            limits: RiskLimits {
                max_order_qty: row.get("max_order_quantity"),
                max_order_notional: row.get("max_order_notional"),
                max_position_qty: row.get("max_position_quantity"),
                max_position_notional: row.get("max_position_notional"),
                ..RiskLimits::default()
            },
        }))
    }

    async fn exposure(&mut self, scope: &RiskScope<'_>) -> Result<Exposure, sqlx::Error> {
        // Suspended and armed orders work too: both can still trade. An armed protective
        // stop counts, so in Reducing a manual close of the full position may be refused
        // until the stop is cancelled. Accepted on purpose.
        // An exit leg of a bracket that waits for its entry (`release_on_fill`) does not count:
        // it has no size yet. It counts from its release.
        // The children of an open algo parent are left out: the parent's leaves already hold their size.
        // A child whose parent has ended counts again.
        // One snapshot: the signed position and each side's working leaves are
        // read in a single statement, so a fill moving quantity from a working
        // order into the position cannot make exposure disappear between reads.
        let row = sqlx::query(
            "SELECT \
                COALESCE((SELECT net_qty::double precision FROM position \
                          WHERE portfolio_id = $1 AND instrument_id = $2), 0)::double precision AS position_qty, \
                COALESCE(SUM(CASE WHEN side = 'buy' THEN leaves_qty ELSE 0 END), 0)::double precision AS working_buy_qty, \
                COALESCE(SUM(CASE WHEN side = 'sell' THEN leaves_qty ELSE 0 END), 0)::double precision AS working_sell_qty \
             FROM order_state \
             WHERE portfolio_id = $1 AND instrument_id = $2 \
               AND status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval') \
               AND NOT release_on_fill \
               AND (contingency IS DISTINCT FROM 'algo' OR NOT EXISTS (SELECT 1 FROM order_state p WHERE p.order_id = order_state.parent_order_id AND p.status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval'))) \
               AND ($3::uuid IS NULL OR order_id <> $3)",
        )
        .bind(scope.portfolio_id)
        .bind(scope.instrument_id)
        .bind(self.exclude_order)
        .fetch_one(&mut *self.conn)
        .await?;

        Ok(Exposure {
            position_qty: row.get("position_qty"),
            working_buy_qty: row.get("working_buy_qty"),
            working_sell_qty: row.get("working_sell_qty"),
        })
    }

    async fn portfolio_risk(&mut self, portfolio_id: Uuid) -> Result<PortfolioRisk, sqlx::Error> {
        // A shared lock makes a state change wait for orders in flight.
        sqlx::query("SELECT 1 FROM portfolio WHERE id = $1 FOR SHARE")
            .bind(portfolio_id)
            .fetch_one(&mut *self.conn)
            .await?;
        portfolio_risk::load(&mut *self.conn, portfolio_id).await
    }

    async fn lock_portfolio(&mut self, portfolio_id: Uuid) -> Result<(), sqlx::Error> {
        // One order at a time per portfolio, so two orders cannot both pass a limit.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("portfolio_risk:{portfolio_id}"))
            .execute(&mut *self.conn)
            .await?;
        Ok(())
    }

    async fn portfolio_exposure(
        &mut self,
        portfolio_id: Uuid,
        instrument_id: &str,
    ) -> Result<PortfolioExposure, sqlx::Error> {
        // One statement: positions, working orders and the instrument rows.
        let rows = sqlx::query(
            "WITH w AS ( \
                SELECT instrument_id, \
                       SUM(CASE WHEN side = 'buy'  THEN leaves_qty ELSE 0 END)::float8 AS buy, \
                       SUM(CASE WHEN side = 'sell' THEN leaves_qty ELSE 0 END)::float8 AS sell, \
                       COUNT(*) AS orders \
                FROM order_state \
                WHERE portfolio_id = $1 AND status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval') \
                  AND NOT release_on_fill \
                  AND (contingency IS DISTINCT FROM 'algo' OR NOT EXISTS (SELECT 1 FROM order_state p WHERE p.order_id = order_state.parent_order_id AND p.status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval'))) \
                  AND ($3::uuid IS NULL OR order_id <> $3) \
                GROUP BY instrument_id), \
             k AS ( \
                SELECT instrument_id FROM position WHERE portfolio_id = $1 AND net_qty <> 0 \
                UNION SELECT instrument_id FROM w \
                UNION SELECT $2::text) \
             SELECT k.instrument_id, i.id AS instrument_key, i.currency, \
                    i.contract_size::float8 AS contract_size, \
                    COALESCE(p.net_qty, 0)::float8 AS position, \
                    COALESCE(w.buy, 0)::float8 AS buy, \
                    COALESCE(w.sell, 0)::float8 AS sell, \
                    COALESCE(w.orders, 0) AS orders \
             FROM k \
             LEFT JOIN position p ON p.portfolio_id = $1 AND p.instrument_id = k.instrument_id \
             LEFT JOIN w ON w.instrument_id = k.instrument_id \
             LEFT JOIN instrument i ON i.id::text = k.instrument_id",
        )
        .bind(portfolio_id)
        .bind(instrument_id)
        .bind(self.exclude_order)
        .fetch_all(&mut *self.conn)
        .await?;
        let base: Option<String> =
            sqlx::query_scalar("SELECT base_currency FROM portfolio WHERE id = $1")
                .bind(portfolio_id)
                .fetch_one(&mut *self.conn)
                .await?;

        let mut out = PortfolioExposure::default();
        for row in rows {
            let id: String = row.get("instrument_id");
            let orders: i64 = row.get("orders");
            out.open_orders += u32::try_from(orders).unwrap_or(u32::MAX);
            let currency: Option<String> = row.get("currency");
            let in_base = base.is_some() && currency == base;
            let is_candidate = id == instrument_id;
            if is_candidate {
                out.candidate_in_base = in_base;
            }
            if !in_base && !is_candidate {
                continue;
            }
            let (position, buy, sell): (f64, f64, f64) = (row.get("position"), row.get("buy"), row.get("sell"));
            let active = position != 0.0 || buy != 0.0 || sell != 0.0;
            let key: Option<i64> = row.get("instrument_key");
            let size: Option<f64> = row.get("contract_size");
            // A mark older than the strategy staleness rule is no price.
            let price = key
                .and_then(|k| self.marks.get_any(k))
                .filter(|m| {
                    chrono::Utc::now()
                        .signed_duration_since(m.ts)
                        .to_std()
                        .map_or(true, |age| age <= crate::strategies::guard::MAX_MARK_AGE)
                })
                .and_then(|m| if m.is_two_sided() { Some(m.mid()) } else { m.last })
                .filter(|p| p.is_finite());
            if is_candidate {
                out.candidate_price = price;
            }
            let value = price.filter(|_| in_base).zip(size).map(|(p, size)| p * size);
            let notional = match value {
                Some(unit) => risk::PositionNotional {
                    position: position * unit,
                    working_buy: buy * unit,
                    working_sell: sell * unit,
                },
                None => {
                    if in_base && active {
                        out.unpriced = true;
                    }
                    risk::PositionNotional::default()
                }
            };
            if is_candidate {
                out.candidate = out.positions.len();
            }
            out.positions.push(notional);
        }
        Ok(out)
    }
}

fn parse_trading_state(value: String) -> Result<TradingState, sqlx::Error> {
    portfolio_risk::parse_state(&value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::orders::state::{OrderSide, OrderType, TimeInForce};

    /// In-memory provider: proves the engine is testable without a database.
    #[derive(Default)]
    struct StubProvider {
        config: Option<RiskConfig>,
        exposure: Exposure,
        portfolio: PortfolioRisk,
        snapshot: PortfolioExposure,
    }

    impl RiskDataProvider for StubProvider {
        async fn risk_config(&mut self, _: &RiskScope<'_>) -> Result<Option<RiskConfig>, sqlx::Error> {
            Ok(self.config.take())
        }

        async fn exposure(&mut self, _: &RiskScope<'_>) -> Result<Exposure, sqlx::Error> {
            Ok(self.exposure)
        }

        async fn lock_portfolio(&mut self, _: Uuid) -> Result<(), sqlx::Error> {
            Ok(())
        }

        async fn portfolio_risk(&mut self, _: Uuid) -> Result<PortfolioRisk, sqlx::Error> {
            Ok(self.portfolio.clone())
        }

        async fn portfolio_exposure(&mut self, _: Uuid, _: &str) -> Result<PortfolioExposure, sqlx::Error> {
            Ok(self.snapshot.clone())
        }
    }

    fn submit(side: OrderSide, quantity: f64, limit_price: Option<f64>) -> SubmitOrder {
        SubmitOrder {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: "c-1".to_string(),
            portfolio_id: Uuid::new_v4().to_string(),
            account_id: Uuid::new_v4().to_string(),
            instrument_id: Uuid::new_v4().to_string(),
            side,
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::Day,
            limit_price,
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity,
            parent_order_id: None,
            spread_price: false,
            reduce_only: false,
            post_only: false,
        }
    }

    async fn run(provider: StubProvider, cmd: &SubmitOrder) -> Result<(), RiskCheckError> {
        run_with(provider, cmd, 1.0).await
    }

    async fn run_with(provider: StubProvider, cmd: &SubmitOrder, contract_size: f64) -> Result<(), RiskCheckError> {
        RiskEngine::new(provider)
            .check_submit(Uuid::new_v4(), cmd, contract_size)
            .await
    }

    fn config(trading_state: TradingState, limits: RiskLimits) -> Option<RiskConfig> {
        Some(RiskConfig { trading_state, limits })
    }

    const NO_LIMITS: RiskLimits = RiskLimits {
        max_order_qty: None,
        max_order_notional: None,
        max_position_qty: None,
        max_position_notional: None,
        price_band_pct: None,
        max_orders_per_sec: None,
    };

    #[tokio::test]
    async fn no_config_passes() {
        let provider = StubProvider {
            config: None,
            exposure: Exposure { position_qty: 0.0, working_buy_qty: 0.0, working_sell_qty: 0.0 },
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 1_000_000.0, None)).await;
        assert!(r.is_ok());
    }

    #[tokio::test]
    async fn halted_scope_rejects() {
        let provider = StubProvider {
            config: config(TradingState::Halted, NO_LIMITS),
            exposure: Exposure { position_qty: 0.0, working_buy_qty: 0.0, working_sell_qty: 0.0 },
            ..Default::default()
        };
        let err = run(provider, &submit(OrderSide::Buy, 1.0, None)).await.unwrap_err();
        match err {
            RiskCheckError::Rejected(r) => assert_eq!(r.code, "trading_halted"),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn order_qty_breach_rejects() {
        let provider = StubProvider {
            config: config(
                TradingState::Active,
                RiskLimits { max_order_qty: Some(100.0), ..NO_LIMITS },
            ),
            exposure: Exposure { position_qty: 0.0, working_buy_qty: 0.0, working_sell_qty: 0.0 },
            ..Default::default()
        };
        let err = run(provider, &submit(OrderSide::Buy, 150.0, None)).await.unwrap_err();
        match err {
            RiskCheckError::Rejected(r) => assert_eq!(r.code, "max_order_qty"),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn exposure_feeds_position_limit() {
        // position 80 + working 15 + buy 10 = 105 > 100
        let provider = StubProvider {
            config: config(
                TradingState::Active,
                RiskLimits { max_position_qty: Some(100.0), ..NO_LIMITS },
            ),
            exposure: Exposure { position_qty: 80.0, working_buy_qty: 15.0, working_sell_qty: 0.0 },
            ..Default::default()
        };
        let err = run(provider, &submit(OrderSide::Buy, 10.0, None)).await.unwrap_err();
        match err {
            RiskCheckError::Rejected(r) => assert_eq!(r.code, "max_position_quantity"),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stop_price_is_the_risk_reference_price() {
        // A sell stop at 100 x 10 is $1000 and breaches a $500 cap. Without a price the check is skipped.
        let limits = RiskLimits { max_order_notional: Some(500.0), ..NO_LIMITS };
        let mut cmd = submit(OrderSide::Sell, 10.0, None);
        cmd.order_type = OrderType::Stop;
        cmd.stop_price = Some(100.0);
        let provider = StubProvider {
            config: config(TradingState::Active, limits),
            exposure: Exposure { position_qty: 0.0, working_buy_qty: 0.0, working_sell_qty: 0.0 },
            ..Default::default()
        };
        match run(provider, &cmd).await.unwrap_err() {
            RiskCheckError::Rejected(r) => assert_eq!(r.code, "max_order_notional"),
            other => panic!("expected notional rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn contract_size_scales_notional() {
        // 1 option contract @ $3 limit. Bare notional $3 passes a $100 cap, but
        // with contract_size 100 the notional is $300 and must breach.
        let limits = RiskLimits { max_order_notional: Some(100.0), ..NO_LIMITS };

        let pass = run_with(
            StubProvider {
                config: config(TradingState::Active, limits),
                exposure: Exposure { position_qty: 0.0, working_buy_qty: 0.0, working_sell_qty: 0.0 },
                ..Default::default()
            },
            &submit(OrderSide::Buy, 1.0, Some(3.0)),
            1.0,
        )
        .await;
        assert!(pass.is_ok(), "notional $3 should pass a $100 cap at multiplier 1");

        let err = run_with(
            StubProvider {
                config: config(TradingState::Active, limits),
                exposure: Exposure { position_qty: 0.0, working_buy_qty: 0.0, working_sell_qty: 0.0 },
                ..Default::default()
            },
            &submit(OrderSide::Buy, 1.0, Some(3.0)),
            100.0,
        )
        .await
        .unwrap_err();
        match err {
            RiskCheckError::Rejected(r) => assert_eq!(r.code, "max_order_notional"),
            other => panic!("expected notional rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn opposing_working_orders_reserve_separately() {
        let provider = StubProvider {
            config: config(
                TradingState::Active,
                RiskLimits { max_position_qty: Some(100.0), ..NO_LIMITS },
            ),
            exposure: Exposure {
                position_qty: 0.0,
                working_buy_qty: 100.0,
                working_sell_qty: 100.0,
            },
            ..Default::default()
        };
        let err = run(provider, &submit(OrderSide::Buy, 100.0, None)).await.unwrap_err();
        match err {
            RiskCheckError::Rejected(r) => assert_eq!(r.code, "max_position_quantity"),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn market_order_without_price_skips_notional() {
        let provider = StubProvider {
            config: config(
                TradingState::Active,
                RiskLimits { max_order_notional: Some(1.0), ..NO_LIMITS },
            ),
            exposure: Exposure::default(),
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 50.0, None)).await;
        assert!(r.is_ok());
    }

    fn portfolio(state: TradingState, limits: risk::PortfolioLimits) -> PortfolioRisk {
        PortfolioRisk { state, limits, base_currency: Some("USD".into()) }
    }

    fn rejected_code(r: Result<(), RiskCheckError>) -> String {
        match r.unwrap_err() {
            RiskCheckError::Rejected(r) => r.code,
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn halted_portfolio_refuses_a_manual_order() {
        let provider = StubProvider {
            portfolio: portfolio(TradingState::Halted, Default::default()),
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 1.0, None)).await;
        assert_eq!(rejected_code(r), "trading_halted");
    }

    #[tokio::test]
    async fn reducing_portfolio_admits_a_reducing_order_and_refuses_a_growing_one() {
        let long = Exposure { position_qty: 10.0, ..Default::default() };
        let stub = || StubProvider {
            portfolio: portfolio(TradingState::Reducing, Default::default()),
            exposure: long,
            ..Default::default()
        };
        assert!(run(stub(), &submit(OrderSide::Sell, 5.0, None)).await.is_ok());
        let r = run(stub(), &submit(OrderSide::Buy, 5.0, None)).await;
        assert_eq!(rejected_code(r), "trading_reducing");
    }

    #[tokio::test]
    async fn portfolio_state_stricter_than_instrument_state_wins() {
        let provider = StubProvider {
            config: config(TradingState::Active, NO_LIMITS),
            portfolio: portfolio(TradingState::Halted, Default::default()),
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 1.0, None)).await;
        assert_eq!(rejected_code(r), "trading_halted");
        // And the other way: the instrument state is stricter.
        let provider = StubProvider {
            config: config(TradingState::Halted, NO_LIMITS),
            portfolio: portfolio(TradingState::Active, Default::default()),
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 1.0, None)).await;
        assert_eq!(rejected_code(r), "trading_halted");
    }

    #[tokio::test]
    async fn exposure_limit_without_a_price_refuses_a_growing_order() {
        let limits = risk::PortfolioLimits { max_gross_exposure: Some(1000.0), ..Default::default() };
        let stub = |position_qty| StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            exposure: Exposure { position_qty, ..Default::default() },
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional::default()],
                candidate_in_base: true,
                unpriced: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let r = run(stub(0.0), &submit(OrderSide::Buy, 1.0, Some(10.0))).await;
        assert_eq!(rejected_code(r), "no_price_for_exposure");
        // An order that cuts the position needs no price.
        assert!(run(stub(5.0), &submit(OrderSide::Sell, 1.0, Some(10.0))).await.is_ok());
    }

    #[tokio::test]
    async fn exposure_limit_refuses_an_order_without_its_own_price() {
        let limits = risk::PortfolioLimits { max_net_exposure: Some(1000.0), ..Default::default() };
        let provider = StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional::default()],
                candidate_in_base: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 1.0, None)).await;
        assert_eq!(rejected_code(r), "no_price_for_exposure");
    }

    #[tokio::test]
    async fn gross_limit_refuses_an_order_that_breaks_it() {
        let limits = risk::PortfolioLimits { max_gross_exposure: Some(1000.0), ..Default::default() };
        let stub = |position| StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional { position, ..Default::default() }],
                candidate_in_base: true,
                ..Default::default()
            },
            ..Default::default()
        };
        // 950 held + 100 ordered > 1000
        let r = run(stub(950.0), &submit(OrderSide::Buy, 10.0, Some(10.0))).await;
        assert_eq!(rejected_code(r), "max_gross_exposure");
        assert!(run(stub(100.0), &submit(OrderSide::Buy, 10.0, Some(10.0))).await.is_ok());
    }

    #[tokio::test]
    async fn open_order_cap_refuses_a_growing_order_but_not_a_reducing_one() {
        let limits = risk::PortfolioLimits { max_open_orders: Some(2), ..Default::default() };
        let stub = |position_qty| StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            exposure: Exposure { position_qty, ..Default::default() },
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional::default()],
                open_orders: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        let r = run(stub(0.0), &submit(OrderSide::Buy, 1.0, None)).await;
        assert_eq!(rejected_code(r), "max_open_orders");
        assert!(run(stub(5.0), &submit(OrderSide::Sell, 1.0, None)).await.is_ok());
    }

    #[tokio::test]
    async fn open_cap_decides_reducing_by_quantity_without_a_price() {
        let limits = risk::PortfolioLimits { max_open_orders: Some(2), ..Default::default() };
        let stub = || StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            exposure: Exposure { position_qty: 10.0, ..Default::default() },
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional::default()],
                open_orders: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(run(stub(), &submit(OrderSide::Sell, 4.0, None)).await.is_ok());
        let r = run(stub(), &submit(OrderSide::Sell, 15.0, None)).await;
        assert_eq!(rejected_code(r), "max_open_orders");
    }

    #[tokio::test]
    async fn a_market_order_is_priced_at_the_mark() {
        let limits = risk::PortfolioLimits { max_gross_exposure: Some(1000.0), ..Default::default() };
        let stub = |candidate_price| StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional::default()],
                candidate_in_base: true,
                candidate_price,
                ..Default::default()
            },
            ..Default::default()
        };
        // 20 x 100 = 2000 > 1000
        let r = run(stub(Some(100.0)), &submit(OrderSide::Buy, 20.0, None)).await;
        assert_eq!(rejected_code(r), "max_gross_exposure");
        assert!(run(stub(Some(10.0)), &submit(OrderSide::Buy, 20.0, None)).await.is_ok());
        let r = run(stub(None), &submit(OrderSide::Buy, 20.0, None)).await;
        assert_eq!(rejected_code(r), "no_price_for_exposure");
    }

    #[tokio::test]
    async fn an_order_that_flips_the_position_is_not_reducing() {
        let limits = risk::PortfolioLimits { max_open_orders: Some(2), ..Default::default() };
        let stub = || StubProvider {
            portfolio: portfolio(TradingState::Active, limits),
            exposure: Exposure { position_qty: 5.0, ..Default::default() },
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional { position: 5.0, ..Default::default() }],
                open_orders: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        // Sell 5 flattens the position: reducing, skips the cap.
        assert!(run(stub(), &submit(OrderSide::Sell, 5.0, Some(1.0))).await.is_ok());
        // Sell 6 flips it: the cap applies.
        let r = run(stub(), &submit(OrderSide::Sell, 6.0, Some(1.0))).await;
        assert_eq!(rejected_code(r), "max_open_orders");
    }

    #[tokio::test]
    async fn money_limits_are_skipped_without_a_base_currency() {
        let limits = risk::PortfolioLimits { max_gross_exposure: Some(1.0), ..Default::default() };
        let provider = StubProvider {
            portfolio: PortfolioRisk { state: TradingState::Active, limits, base_currency: None },
            snapshot: PortfolioExposure {
                positions: vec![risk::PositionNotional::default()],
                candidate_in_base: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(run(provider, &submit(OrderSide::Buy, 100.0, Some(100.0))).await.is_ok());
    }

    #[tokio::test]
    async fn no_portfolio_limit_row_passes() {
        let provider = StubProvider::default();
        assert!(run(provider, &submit(OrderSide::Buy, 1_000_000.0, Some(1.0))).await.is_ok());
    }

    /// A disposable database selected explicitly, never the shared dev config.
    /// Run with `OMS_TEST_DATABASE_URL=postgres://… cargo test -- --ignored`.
    async fn isolated_pool() -> sqlx::PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL")
            .expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("connect isolated test database")
    }

    struct Fixture {
        principal_id: Uuid,
        portfolio_id: Uuid,
        account_id: Uuid,
        broker_code: String,
        instrument_id: String,
    }

    async fn seed_fixture(pool: &sqlx::PgPool) -> Fixture {
        let suffix = Uuid::new_v4().simple().to_string();
        let fixture = Fixture {
            principal_id: Uuid::new_v4(),
            portfolio_id: Uuid::new_v4(),
            account_id: Uuid::new_v4(),
            broker_code: format!("T{}", &suffix[..10].to_uppercase()),
            instrument_id: format!("TEST{}", &suffix[..12]),
        };
        sqlx::query("INSERT INTO principal (id, code, principal_type, status) VALUES ($1, $2, 'STRATEGY', 'ACTIVE')")
            .bind(fixture.principal_id)
            .bind(format!("p-{suffix}"))
            .execute(pool)
            .await
            .expect("seed principal");
        sqlx::query("INSERT INTO principal_role (principal_id, role_code) VALUES ($1, 'strategy')")
            .bind(fixture.principal_id)
            .execute(pool)
            .await
            .expect("seed role");
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'risk test', 'ACTIVE')")
            .bind(fixture.portfolio_id)
            .bind(format!("pf-{suffix}"))
            .execute(pool)
            .await
            .expect("seed portfolio");
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')")
            .bind(&fixture.broker_code)
            .bind(&fixture.broker_code)
            .execute(pool)
            .await
            .expect("seed broker connection");
        sqlx::query("INSERT INTO account (id, code, broker_connection_code, external_account_ref, status) VALUES ($1, $2, $3, $4, 'ACTIVE')")
            .bind(fixture.account_id)
            .bind(format!("a-{suffix}"))
            .bind(&fixture.broker_code)
            .bind(format!("ext-{suffix}"))
            .execute(pool)
            .await
            .expect("seed account");
        fixture
    }

    async fn cleanup_fixture(pool: &sqlx::PgPool, fixture: &Fixture) {
        for (sql, bind) in [
            ("DELETE FROM order_state WHERE portfolio_id = $1", fixture.portfolio_id),
            ("DELETE FROM risk_limits WHERE portfolio_id = $1", fixture.portfolio_id),
            ("DELETE FROM position WHERE portfolio_id = $1", fixture.portfolio_id),
            ("DELETE FROM account WHERE id = $1", fixture.account_id),
        ] {
            let _ = sqlx::query(sql).bind(bind).execute(pool).await;
        }
        let _ = sqlx::query("DELETE FROM broker_connection WHERE code = $1")
            .bind(&fixture.broker_code)
            .execute(pool)
            .await;
        let _ = sqlx::query("DELETE FROM portfolio WHERE id = $1")
            .bind(fixture.portfolio_id)
            .execute(pool)
            .await;
        let _ = sqlx::query("DELETE FROM principal WHERE id = $1")
            .bind(fixture.principal_id)
            .execute(pool)
            .await;
    }

    async fn seed_order(
        pool: &sqlx::PgPool,
        fixture: &Fixture,
        side: &str,
        leaves: f64,
        status: &str,
    ) {
        sqlx::query(
            "INSERT INTO order_state \
             (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
              instrument_id, side, order_type, time_in_force, original_qty, leaves_qty, cum_qty, status, version) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'limit', 'day', $9, $9, 0, $10, 0)",
        )
        .bind(Uuid::new_v4())
        .bind(format!("c-{}", Uuid::new_v4()))
        .bind(fixture.principal_id)
        .bind(fixture.portfolio_id)
        .bind(fixture.account_id)
        .bind(&fixture.broker_code)
        .bind(&fixture.instrument_id)
        .bind(side)
        .bind(leaves)
        .bind(status)
        .execute(pool)
        .await
        .expect("seed order");
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn directional_exposure_reads_one_snapshot() {
        let pool = isolated_pool().await;
        let fixture = seed_fixture(&pool).await;
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 25, 100, 0)")
            .bind(fixture.portfolio_id)
            .bind(&fixture.instrument_id)
            .execute(&pool)
            .await
            .expect("seed position");
        seed_order(&pool, &fixture, "buy", 100.0, "submitted").await;
        seed_order(&pool, &fixture, "sell", 100.0, "partially_filled").await;

        let mut tx = pool.begin().await.expect("begin");
        let exposure = PgRiskDataProvider::new(&mut tx)
            .exposure(&RiskScope {
                portfolio_id: fixture.portfolio_id,
                instrument_id: &fixture.instrument_id,
            })
            .await
            .expect("read exposure");
        tx.rollback().await.expect("rollback");

        cleanup_fixture(&pool, &fixture).await;

        assert_eq!(exposure.position_qty, 25.0);
        assert_eq!(exposure.working_buy_qty, 100.0);
        assert_eq!(exposure.working_sell_qty, 100.0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn suspended_and_armed_orders_are_working_exposure() {
        let pool = isolated_pool().await;
        let fixture = seed_fixture(&pool).await;
        seed_order(&pool, &fixture, "sell", 4.0, "suspended").await;
        seed_order(&pool, &fixture, "sell", 2.0, "armed").await;
        seed_order(&pool, &fixture, "buy", 7.0, "canceled").await;
        let mut tx = pool.begin().await.expect("begin");
        let exposure = PgRiskDataProvider::new(&mut tx)
            .exposure(&RiskScope { portfolio_id: fixture.portfolio_id, instrument_id: &fixture.instrument_id })
            .await
            .expect("read exposure");
        tx.rollback().await.expect("rollback");
        cleanup_fixture(&pool, &fixture).await;
        assert_eq!((exposure.working_buy_qty, exposure.working_sell_qty), (0.0, 6.0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn portfolio_exposure_values_positions_and_orders_at_the_mark() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        sqlx::query("INSERT INTO venue (code, name) VALUES ('CRYPTO', 'c') ON CONFLICT DO NOTHING").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO currency (code, name) VALUES ('USDT', 'tether') ON CONFLICT DO NOTHING").execute(&pool).await.unwrap();
        let inst = crate::handlers::tests::seed_instrument(&pool, "PX").await;
        let other = crate::handlers::tests::seed_instrument(&pool, "PY").await;
        let currency: String = sqlx::query_scalar("SELECT currency FROM instrument WHERE id = $1").bind(inst).fetch_one(&pool).await.unwrap();
        let mut fixture = seed_fixture(&pool).await;
        fixture.instrument_id = inst.to_string();
        sqlx::query("UPDATE portfolio SET base_currency = $2 WHERE id = $1").bind(fixture.portfolio_id).bind(&currency).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 10, 1, 0)")
            .bind(fixture.portfolio_id).bind(inst.to_string()).execute(&pool).await.unwrap();
        seed_order(&pool, &fixture, "buy", 5.0, "submitted").await;
        seed_order(&pool, &fixture, "sell", 3.0, "routed").await;
        seed_order(&pool, &fixture, "buy", 9.0, "filled").await;
        seed_order(&pool, &fixture, "buy", 1.0, "suspended").await;
        let marks = MarkStore::new();
        marks.set(inst, 1.9, 2.1, None, "TEST", false);
        let stale = MarkStore::new();
        stale.set_at(inst, 1.9, 2.1, chrono::Utc::now() - chrono::Duration::minutes(5));

        let mut tx = pool.begin().await.unwrap();
        let mut provider = PgRiskDataProvider::with_marks(&mut tx, marks.clone());
        let pr = provider.portfolio_risk(fixture.portfolio_id).await.unwrap();
        let snap = provider.portfolio_exposure(fixture.portfolio_id, &inst.to_string()).await.unwrap();
        // A new instrument without a position or mark is not "unpriced".
        let fresh = provider.portfolio_exposure(fixture.portfolio_id, &other.to_string()).await.unwrap();
        // No mark for the held instrument is unpriced.
        let mut bare = PgRiskDataProvider::new(&mut tx);
        let unpriced = bare.portfolio_exposure(fixture.portfolio_id, &inst.to_string()).await.unwrap();
        // A stale mark is no price.
        let mut old = PgRiskDataProvider::with_marks(&mut tx, stale);
        let aged = old.portfolio_exposure(fixture.portfolio_id, &inst.to_string()).await.unwrap();
        tx.rollback().await.unwrap();

        assert_eq!((pr.state, pr.base_currency.as_deref()), (TradingState::Active, Some(currency.as_str())));
        assert_eq!(snap.open_orders, 3, "submitted, routed and suspended count");
        assert_eq!(snap.candidate_price, Some(2.0));
        assert!(snap.candidate_in_base && !snap.unpriced);
        let n = &snap.positions[snap.candidate];
        assert_eq!((n.position, n.working_buy, n.working_sell), (20.0, 12.0, 6.0));
        assert!(!fresh.unpriced && fresh.positions.len() == 2);
        assert!(unpriced.unpriced);
        assert!(aged.unpriced && aged.candidate_price.is_none());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn concurrent_submits_share_capacity() {
        let pool = isolated_pool().await;
        let fixture = seed_fixture(&pool).await;
        sqlx::query("INSERT INTO risk_limits (portfolio_id, instrument_id, trading_state, max_position_quantity) VALUES ($1, $2, 'ACTIVE', 100)")
            .bind(fixture.portfolio_id)
            .bind(&fixture.instrument_id)
            .execute(&pool)
            .await
            .expect("seed risk limits");
        let cmd = SubmitOrder {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: "race".into(),
            portfolio_id: fixture.portfolio_id.to_string(),
            account_id: fixture.account_id.to_string(),
            instrument_id: fixture.instrument_id.clone(),
            side: OrderSide::Buy,
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::Day,
            limit_price: Some(100.0),
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity: 60.0,
            parent_order_id: None,
            spread_price: false,
            reduce_only: false,
            post_only: false,
        };

        let first_pool = pool.clone();
        let first_fixture = Fixture {
            principal_id: fixture.principal_id,
            portfolio_id: fixture.portfolio_id,
            account_id: fixture.account_id,
            broker_code: fixture.broker_code.clone(),
            instrument_id: fixture.instrument_id.clone(),
        };
        let first_cmd = cmd.clone();
        let first = tokio::spawn(async move {
            let mut tx = first_pool.begin().await.expect("begin first");
            RiskEngine::new(PgRiskDataProvider::new(&mut tx))
                .check_submit(first_fixture.portfolio_id, &first_cmd, 1.0)
                .await
                .expect("first submit passes");
            sqlx::query(
                "INSERT INTO order_state \
                 (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                  instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'buy', 'limit', 'day', 100, 60, 60, 0, 'submitted', 0)",
            )
            .bind(Uuid::new_v4())
            .bind(format!("c-{}", Uuid::new_v4()))
            .bind(first_fixture.principal_id)
            .bind(first_fixture.portfolio_id)
            .bind(first_fixture.account_id)
            .bind(&first_fixture.broker_code)
            .bind(&first_fixture.instrument_id)
            .execute(&mut *tx)
            .await
            .expect("insert first order");
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            tx.commit().await.expect("commit first");
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let mut tx = pool.begin().await.expect("begin second");
        let second = RiskEngine::new(PgRiskDataProvider::new(&mut tx))
            .check_submit(fixture.portfolio_id, &cmd, 1.0)
            .await;
        tx.rollback().await.expect("rollback second");
        first.await.expect("first task");

        cleanup_fixture(&pool, &fixture).await;

        match second {
            Err(RiskCheckError::Rejected(r)) => assert_eq!(r.code, "max_position_quantity"),
            other => panic!("expected the second submit to be rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn within_limits_passes() {
        let provider = StubProvider {
            config: config(
                TradingState::Active,
                RiskLimits {
                    max_order_qty: Some(100.0),
                    max_order_notional: Some(10_000.0),
                    max_position_qty: Some(500.0),
                    max_position_notional: Some(50_000.0),
                    ..NO_LIMITS
                },
            ),
            exposure: Exposure { position_qty: 50.0, working_buy_qty: 10.0, working_sell_qty: 0.0 },
            ..Default::default()
        };
        let r = run(provider, &submit(OrderSide::Buy, 20.0, Some(100.0))).await;
        assert!(r.is_ok());
    }
}
