//! Position projection (read model). It holds net quantity, cost basis and realized P&L
//! per (portfolio, instrument), and fill events keep it current.
//! It is not part of the event-sourced order aggregate.
//! Unrealized P&L is not stored. It needs a market-data mark.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};

use crate::pricing::{step_str, Priced};
use crate::valuation::Valuation as Ladder;
use serde::Serialize;

use crate::money::{BaseTotal, Money};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::domain::orders::events::{OrderDomainEvent, OrderEventPayload};
use crate::domain::orders::state::OrderSide;
use crate::fees::FeeEffect;

/// The signed holding, average cost and realized P&L. This type has no database access.
/// `avg_cost` is the average price of the open position (>= 0; 0 when flat).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionMath {
    pub net_qty: f64, // signed: + long, - short
    pub avg_cost: f64,
    pub realized_pnl: f64,
}

impl PositionMath {
    pub const FLAT: PositionMath = PositionMath { net_qty: 0.0, avg_cost: 0.0, realized_pnl: 0.0 };

    /// Applies one fill (`qty` > 0) with average-cost accounting.
    pub fn apply_fill(self, side: OrderSide, qty: f64, price: f64) -> PositionMath {
        let signed = match side {
            OrderSide::Buy => qty,
            OrderSide::Sell => -qty,
        };
        let (n, c) = (self.net_qty, self.avg_cost);

        // Flat to open, at the fill price.
        if n == 0.0 {
            return PositionMath { net_qty: signed, avg_cost: price, ..self };
        }
        // Increasing (the fill has the sign of the position): blend the cost.
        if (n > 0.0) == (signed > 0.0) {
            let new_abs = n.abs() + qty;
            return PositionMath {
                net_qty: n + signed,
                avg_cost: (n.abs() * c + qty * price) / new_abs,
                ..self
            };
        }
        // Reducing, closing or flipping (the fill has the opposite sign).
        let close = qty.min(n.abs());
        let sign_n = if n > 0.0 { 1.0 } else { -1.0 };
        let realized_pnl = self.realized_pnl + close * (price - c) * sign_n;
        if qty <= n.abs() {
            let net_qty = n + signed;
            PositionMath {
                net_qty,
                avg_cost: if net_qty == 0.0 { 0.0 } else { c }, // unchanged until flat
                realized_pnl,
            }
        } else {
            // The fill flips through zero. The remainder opens a new position at the fill price.
            let remainder = qty - n.abs();
            PositionMath {
                net_qty: if signed > 0.0 { remainder } else { -remainder },
                avg_cost: price,
                realized_pnl,
            }
        }
    }

    /// Applies a venue fee (charge > 0, rebate < 0).
    /// Quote fee: it changes realized P&L.
    /// Base fee: the held quantity always drops by the amount. Cost and realized P&L stay unchanged.
    /// The quantity may leave a residual or cross zero.
    /// Other fee: no position effect.
    pub fn apply_fee(self, amount: f64, effect: FeeEffect) -> PositionMath {
        match effect {
            FeeEffect::Quote => PositionMath { realized_pnl: self.realized_pnl - amount, ..self },
            FeeEffect::Base => PositionMath { net_qty: self.net_qty - amount, ..self },
            FeeEffect::Other => self,
        }
    }

    /// Reduces the open position by `qty` toward zero. Cost basis stays and no P&L is realized.
    /// This is the source side of an allocation transfer, which only passes the position on.
    /// The caller guarantees `qty <= |net_qty|`.
    pub fn reduce_at_cost(self, qty: f64) -> PositionMath {
        let sign_n = if self.net_qty >= 0.0 { 1.0 } else { -1.0 };
        let net_qty = self.net_qty - sign_n * qty;
        PositionMath {
            net_qty,
            avg_cost: if net_qty == 0.0 { 0.0 } else { self.avg_cost },
            realized_pnl: self.realized_pnl,
        }
    }
}

/// Instrument class, as stored in `instrument.instrument_class`.
/// It selects the valuation formula in [`value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstrumentClass {
    Spot,
    Future,
    Option,
    Perpetual,
    Other,
}

impl InstrumentClass {
    /// Maps the database code. An unknown code gives `Other`.
    pub fn from_db(code: &str) -> InstrumentClass {
        match code {
            "SPOT" => InstrumentClass::Spot,
            "FUTURE" => InstrumentClass::Future,
            "OPTION" => InstrumentClass::Option,
            "PERPETUAL" => InstrumentClass::Perpetual,
            _ => InstrumentClass::Other,
        }
    }
}

/// Mark-to-market valuation of an open position.
///
/// Both figures take their sign from `net_qty`.
/// A short (`net_qty < 0`) has a negative market value and profits when the mark falls below `avg_cost`.
/// `contract_size` scales the result into money: 100 for an option, 1 for spot.
/// The function dispatches on `class`. Every class is linear today.
pub fn value(class: InstrumentClass, net_qty: f64, avg_cost: f64, contract_size: f64, mid: f64) -> Valuation {
    match class {
        // Inverse (coin-margined) perpetuals need a separate arm here.
        // Unrealized P&L is qty × size × (1/avg − 1/mark), and market value is in the base coin.
        // Until then they use the linear formula.
        InstrumentClass::Spot
        | InstrumentClass::Future
        | InstrumentClass::Option
        | InstrumentClass::Perpetual
        | InstrumentClass::Other => Valuation {
            market_value: net_qty * mid * contract_size,
            unrealized_pnl: (mid - avg_cost) * net_qty * contract_size,
        },
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Valuation {
    pub market_value: f64,
    pub unrealized_pnl: f64,
}

/// A position row as returned by the API.
///
/// `realized_pnl` comes from the projection.
/// The mark-dependent fields come from the valuation ladder at request time (see [`crate::pricing`]).
/// The ladder uses the mid, the last trade, or the last official close.
/// The fields are `None` when the ladder finds no price.
/// A position that cannot be valued is a normal state, not an error.
/// It shows as a gap with `no_price_reason`, not as a zero.
///
/// Every money field is a [`Money`]: the amount in the instrument's currency
/// and, in `base`, the same amount in the portfolio's base currency. Prices
/// (`avg_cost`, `mark`, `prev_close`) stay in the instrument's currency.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Position {
    pub portfolio_id: Uuid,
    pub instrument_id: String,
    /// Ticker of the instrument; None when the master row is missing.
    pub instrument_symbol: Option<String>,
    /// Display name of the instrument; None when the master row is missing.
    pub instrument_name: Option<String>,
    /// The instrument's own currency: the currency of its prices and of every
    /// money field's `amount`.
    pub currency: String,
    pub net_qty: f64,
    pub avg_cost: f64,
    pub realized_pnl: Money,
    /// `net_qty * mark * contract_size`. It is signed, so shorts are negative. None = no price.
    pub market_value: Option<Money>,
    /// `(mark - avg_cost) * net_qty * contract_size`. None = no price.
    pub unrealized_pnl: Option<Money>,
    /// Value now minus value at `prev_close`; None without a price or a baseline.
    pub day_pnl: Option<Money>,
    pub updated_at: DateTime<Utc>,
    #[serde(flatten)]
    pub marked: Marked,
    /// Fees in currencies that do not touch the position (for example BNB on a USDT pair),
    /// summed per currency. Empty when there are none.
    pub other_fees: Vec<Money>,
}

impl Position {
    /// The money fields of a row, from its marked values, through `fx`.
    pub fn money_fields(fx: &crate::money::Converter, currency: &str, realized_pnl: f64, m: &Marked) -> (Money, Option<Money>, Option<Money>, Option<Money>) {
        (
            fx.money(realized_pnl, currency),
            m.market_value.map(|v| fx.money(v, currency)),
            m.unrealized_pnl.map(|v| fx.money(v, currency)),
            m.day_pnl.map(|v| fx.money(v, currency)),
        )
    }
}

/// The mark-dependent fields of a position row.
/// The three amounts here are the raw values in the instrument's currency; the
/// API sends them as [`Money`] on [`Position`] instead.
#[derive(Debug, Clone, Default, PartialEq, Serialize, utoipa::ToSchema)]
pub struct Marked {
    /// The price the position is valued at; None = no price.
    pub mark: Option<f64>,
    /// `net_qty * mark * contract_size`. It is signed, so shorts are negative.
    #[serde(skip)]
    pub market_value: Option<f64>,
    /// `(mark - avg_cost) * net_qty * contract_size`. It is signed, so it is correct for shorts.
    #[serde(skip)]
    pub unrealized_pnl: Option<f64>,
    /// As-of time of the price: the quote's receipt, or the session's close.
    pub mark_ts: Option<DateTime<Utc>>,
    /// Which rung of the ladder priced it: `mid`, `last` or `close`.
    pub mark_step: Option<String>,
    /// Priced at the last mark of the session, after the venue closed and before the official close is stored.
    /// `mark_step` is `last`. This is "at close".
    pub mark_at_close: bool,
    /// Product code of the source (feed for mid/last, close source for close).
    pub mark_source: Option<String>,
    /// The quote is exchange-delayed data.
    pub mark_delayed: bool,
    /// Session date of the close, when `mark_step` is `close`.
    pub mark_close_date: Option<NaiveDate>,
    /// Why there is no price (e.g. "no data source set up", "IBKR line limit").
    pub no_price_reason: Option<String>,
    /// Official close of the previous session (Day P&L's baseline).
    pub prev_close: Option<f64>,
    /// Value now minus value at `prev_close`; None without a price or a baseline.
    #[serde(skip)]
    pub day_pnl: Option<f64>,
}

/// Value a holding at its ladder price.
pub fn mark_position(class: InstrumentClass, net_qty: f64, avg_cost: f64, contract_size: f64, priced: &Priced) -> Marked {
    let prev_close = priced.prev_close;
    match &priced.valuation {
        Ladder::NoPrice { reason } => Marked { no_price_reason: Some(reason.clone()), prev_close, ..Marked::default() },
        Ladder::Priced { price, step, source, delayed, as_of, close_date, at_close } => {
            let now = value(class, net_qty, avg_cost, contract_size, *price);
            // Value now minus value at the close of the previous session.
            let day_pnl = prev_close.map(|prev| now.market_value - value(class, net_qty, avg_cost, contract_size, prev).market_value);
            Marked {
                mark: Some(*price),
                market_value: Some(now.market_value),
                unrealized_pnl: Some(now.unrealized_pnl),
                mark_ts: Some(*as_of),
                mark_step: Some(step_str(*step).to_string()),
                mark_at_close: *at_close,
                mark_source: Some(source.clone()),
                mark_delayed: *delayed,
                mark_close_date: *close_date,
                no_price_reason: None,
                prev_close,
                day_pnl,
            }
        }
    }
}

/// Totals of the positions in one currency, in that currency's own amounts.
/// Mark-dependent sums cover priced positions only. `unpriced` counts the open positions left out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, utoipa::ToSchema)]
pub struct CurrencyTotals {
    pub currency: String,
    /// Position rows in this currency (open and flat).
    pub positions: u32,
    /// Open (non-flat) positions in this currency.
    pub open: u32,
    /// Open positions without a price, left out of the mark-dependent sums.
    pub unpriced: u32,
    pub realized_pnl: f64,
    pub unrealized_pnl: f64,
    pub market_value: f64,
    /// Sum of |market_value|.
    pub gross_exposure: f64,
    pub day_pnl: f64,
    /// Open positions left out of `day_pnl` (no price or no previous close).
    pub day_pnl_missing: u32,
}

/// Portfolio totals in the base currency, built only from the rows' `base`
/// amounts, so amounts in different currencies are never added.
#[derive(Debug, Clone, Default, PartialEq, Serialize, utoipa::ToSchema)]
pub struct PortfolioTotals {
    /// Position rows (open and flat).
    pub positions: u32,
    /// Open positions without a price.
    pub unpriced: u32,
    /// The portfolio's base currency. None when it has none: then there are
    /// no base totals, only `currencies`.
    pub base_currency: Option<String>,
    /// The sums in `base_currency`; None without a base currency.
    pub base: Option<BaseTotals>,
    /// Per currency, in each currency's own amounts. In first-seen currency order.
    pub currencies: Vec<CurrencyTotals>,
}

/// Sums in the base currency. A row is left out of a sum when it has no value
/// for it (no price, no previous close) or no rate into the base currency;
/// the `*_missing` counts say how many open positions that was.
#[derive(Debug, Clone, Default, PartialEq, Serialize, utoipa::ToSchema)]
pub struct BaseTotals {
    pub market_value: f64,
    /// Sum of |market_value|.
    pub gross_exposure: f64,
    pub unrealized_pnl: f64,
    pub day_pnl: f64,
    pub realized_pnl: f64,
    /// Open positions left out of `market_value`, `gross_exposure` and `unrealized_pnl`.
    pub value_missing: u32,
    /// Open positions left out of `day_pnl`.
    pub day_pnl_missing: u32,
    /// Rows left out of `realized_pnl` (no rate into the base currency).
    pub realized_missing: u32,
    /// Priced rows whose currency has no rate into the base currency.
    pub unconverted: u32,
}

/// Sums positions into [`PortfolioTotals`].
/// A flat position counts toward realized P&L only. It is never "unpriced".
pub fn totals(positions: &[Position], base_currency: Option<&str>) -> PortfolioTotals {
    let mut out = PortfolioTotals { base_currency: base_currency.map(str::to_string), ..PortfolioTotals::default() };
    for p in positions {
        let i = match out.currencies.iter().position(|c| c.currency == p.currency) {
            Some(i) => i,
            None => {
                out.currencies.push(CurrencyTotals { currency: p.currency.clone(), ..CurrencyTotals::default() });
                out.currencies.len() - 1
            }
        };
        let t = &mut out.currencies[i];
        t.positions += 1;
        t.realized_pnl += p.realized_pnl.amount;
        if p.net_qty == 0.0 {
            continue;
        }
        t.open += 1;
        match (&p.market_value, &p.unrealized_pnl) {
            (Some(mv), Some(u)) => {
                t.market_value += mv.amount;
                t.gross_exposure += mv.amount.abs();
                t.unrealized_pnl += u.amount;
            }
            _ => t.unpriced += 1,
        }
        match &p.day_pnl {
            Some(d) => t.day_pnl += d.amount,
            None => t.day_pnl_missing += 1,
        }
    }
    out.positions = out.currencies.iter().map(|c| c.positions).sum();
    out.unpriced = out.currencies.iter().map(|c| c.unpriced).sum();
    out.base = base_currency.map(|b| base_totals(positions, b));
    out
}

fn base_totals(positions: &[Position], base: &str) -> BaseTotals {
    let (mut mv, mut gross, mut up, mut day, mut realized) =
        (BaseTotal::new(base), BaseTotal::new(base), BaseTotal::new(base), BaseTotal::new(base), BaseTotal::new(base));
    let mut out = BaseTotals::default();
    for p in positions {
        realized.add(&p.realized_pnl);
        let converts = |m: &Money| m.base.is_some();
        if [&p.market_value, &p.unrealized_pnl, &p.day_pnl].iter().any(|m| m.as_ref().is_some_and(|m| !converts(m))) {
            out.unconverted += 1;
        }
        if p.net_qty == 0.0 {
            continue;
        }
        match (&p.market_value, &p.unrealized_pnl) {
            (Some(m), Some(u)) => {
                let ok = mv.add(m) & gross.add_mapped(m, f64::abs) & up.add(u);
                if !ok {
                    out.value_missing += 1;
                }
            }
            _ => out.value_missing += 1,
        }
        match &p.day_pnl {
            Some(d) if day.add(d) => {}
            _ => out.day_pnl_missing += 1,
        }
    }
    out.market_value = mv.amount();
    out.gross_exposure = gross.amount();
    out.unrealized_pnl = up.amount();
    out.day_pnl = day.amount();
    out.realized_pnl = realized.amount();
    out.realized_missing = realized.missing();
    out
}

/// Reads the current position with FOR UPDATE, or FLAT if none exists.
async fn load(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
) -> Result<PositionMath, sqlx::Error> {
    let row = sqlx::query(
        "SELECT net_qty::double precision AS net_qty, \
                avg_cost::double precision AS avg_cost, \
                realized_pnl::double precision AS realized_pnl \
         FROM position WHERE portfolio_id = $1 AND instrument_id = $2 FOR UPDATE",
    )
    .bind(portfolio_id)
    .bind(instrument_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        Some(r) => PositionMath {
            net_qty: r.get("net_qty"),
            avg_cost: r.get("avg_cost"),
            realized_pnl: r.get("realized_pnl"),
        },
        None => PositionMath::FLAT,
    })
}

async fn upsert(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
    p: PositionMath,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO position \
            (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl, updated_at) \
         VALUES ($1, $2, $3, $4, $5, now()) \
         ON CONFLICT (portfolio_id, instrument_id) DO UPDATE SET \
            net_qty = EXCLUDED.net_qty, avg_cost = EXCLUDED.avg_cost, \
            realized_pnl = EXCLUDED.realized_pnl, updated_at = now()",
    )
    .bind(portfolio_id)
    .bind(instrument_id)
    .bind(p.net_qty)
    .bind(p.avg_cost)
    .bind(p.realized_pnl)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Canonical replay order of position inputs. This is the only definition.
/// The per-position rebuild and the full rebuild both use it.
/// A fill's time is its trade time (`occurred_at`, else booking time).
/// A fee takes the time of its fill.
/// Equal times break on execution id (bytewise).
/// Then a fee sorts after its own fill. Then append order decides.
const CANONICAL_ORDER: &str = "trade_at, execution_id COLLATE \"C\", is_fee, global_position";

/// Trade time of the fill `exec` (an execution id expression) on order `order`.
/// NULL when that fill is not booked.
pub(crate) fn fill_time_sql(order: &str, exec: &str) -> String {
    format!(
        "(SELECT COALESCE(f.occurred_at, f.created_at) FROM order_event f \
          WHERE f.order_id = {order} AND f.event_type IN ('order_partially_filled', 'order_filled') \
            AND f.payload_json->'payload'->>'execution_id' = {exec} \
          ORDER BY f.global_position LIMIT 1)"
    )
}

/// Every input the incremental path applies, in [`CANONICAL_ORDER`].
/// Inputs are fills, fees, allocation transfers, allocation fee shares and funding shares, for one portfolio ($1, NULL = all)
/// and one instrument ($2, NULL = all).
/// A transfer sits at its own time and touches both sides.
/// A fee share is a quote fee that moves between two sides. It commutes and takes no ordering key.
/// A funding share is a quote fee at its payment time. It commutes too.
/// A reported fill (and its Quote or Base fees) joins at its trade time.
/// It uses its own pinned portfolio (an admin rebook), else the portfolio of its strategy.
/// Reported fills and transfers carry no global_position.
/// A missing global_position sorts NULLS LAST. This key only breaks ties that the earlier keys leave.
/// The execution id of a reported row is `venue|account_ref|exec_id`.
/// Ingest passes it to [`persist_fill`].
/// So one exec id reused on two venues still sorts one way.
fn replay_sql() -> String {
    let fee_fill_time = fill_time_sql("e.order_id", "e.payload_json->'payload'->>'execution_id'");
    format!(
        "SELECT * FROM ( \
           SELECT os.portfolio_id, os.instrument_id, os.side, e.event_type AS kind, e.payload_json, \
                  NULL::float8 AS qty, NULL::float8 AS price, \
                  CASE WHEN e.event_type = 'order_fee_charged' \
                       THEN COALESCE({fee_fill_time}, e.occurred_at, e.created_at) \
                       ELSE COALESCE(e.occurred_at, e.created_at) END AS trade_at, \
                  e.payload_json->'payload'->>'execution_id' AS execution_id, \
                  (e.event_type = 'order_fee_charged') AS is_fee, e.global_position \
           FROM order_event e JOIN order_state os ON os.order_id = e.order_id \
           WHERE e.event_type IN ('order_partially_filled', 'order_filled', 'order_fee_charged') \
             AND ($1::uuid IS NULL OR os.portfolio_id = $1) AND ($2::text IS NULL OR os.instrument_id = $2) \
           UNION ALL \
           SELECT a.from_portfolio_id, a.instrument_id, os.side, 'transfer_out', NULL, \
                  a.qty::float8, a.price::float8, a.created_at, NULL, false, NULL \
           FROM allocation a JOIN order_state os ON os.order_id = a.order_id \
           WHERE ($1::uuid IS NULL OR a.from_portfolio_id = $1) AND ($2::text IS NULL OR a.instrument_id = $2) \
           UNION ALL \
           SELECT a.to_portfolio_id, a.instrument_id, os.side, 'transfer_in', NULL, \
                  a.qty::float8, a.price::float8, a.created_at, NULL, false, NULL \
           FROM allocation a JOIN order_state os ON os.order_id = a.order_id \
           WHERE ($1::uuid IS NULL OR a.to_portfolio_id = $1) AND ($2::text IS NULL OR a.instrument_id = $2) \
           UNION ALL \
           SELECT f.from_portfolio_id, f.instrument_id, os.side, 'fee_out', NULL, \
                  f.amount::float8, NULL, f.created_at, NULL, false, NULL \
           FROM allocation_fee f JOIN order_state os ON os.order_id = f.order_id \
           WHERE ($1::uuid IS NULL OR f.from_portfolio_id = $1) AND ($2::text IS NULL OR f.instrument_id = $2) \
           UNION ALL \
           SELECT f.to_portfolio_id, f.instrument_id, os.side, 'fee_in', NULL, \
                  f.amount::float8, NULL, f.created_at, NULL, false, NULL \
           FROM allocation_fee f JOIN order_state os ON os.order_id = f.order_id \
           WHERE ($1::uuid IS NULL OR f.to_portfolio_id = $1) AND ($2::text IS NULL OR f.instrument_id = $2) \
           UNION ALL \
           SELECT COALESCE(rf.portfolio_id, s.portfolio_id), rf.instrument_id::text, lower(rf.side), 'reported_fill', NULL, \
                  rf.qty::float8, rf.price::float8, rf.trade_time, rf.venue || '|' || rf.account_ref || '|' || rf.exec_id, false, NULL \
           FROM reported_fill rf JOIN strategy s ON s.code = rf.strategy_code \
           WHERE ($1::uuid IS NULL OR COALESCE(rf.portfolio_id, s.portfolio_id) = $1) AND ($2::text IS NULL OR rf.instrument_id::text = $2) \
           UNION ALL \
           SELECT COALESCE(rf.portfolio_id, s.portfolio_id), rf.instrument_id::text, lower(rf.side), 'reported_fee', \
                  jsonb_build_object('effect', rf.fee_effect), \
                  rf.fee::float8, NULL, rf.trade_time, rf.venue || '|' || rf.account_ref || '|' || rf.exec_id, true, NULL \
           FROM reported_fill rf JOIN strategy s ON s.code = rf.strategy_code \
           WHERE rf.fee IS NOT NULL AND rf.fee_effect IN ('Quote', 'Base') \
             AND ($1::uuid IS NULL OR COALESCE(rf.portfolio_id, s.portfolio_id) = $1) AND ($2::text IS NULL OR rf.instrument_id::text = $2) \
           UNION ALL \
           SELECT fs.portfolio_id, fs.instrument_id, 'buy', 'funding', NULL, \
                  fs.amount::float8, NULL, fp.paid_at, NULL, true, NULL \
           FROM funding_share fs JOIN funding_payment fp ON fp.id = fs.funding_payment_id \
           WHERE ($1::uuid IS NULL OR fs.portfolio_id = $1) AND ($2::text IS NULL OR fs.instrument_id = $2) \
         ) r ORDER BY {CANONICAL_ORDER}"
    )
}

/// An input's place in [`CANONICAL_ORDER`], without the append order.
/// A new input is appended last. It sorts before the last input of the position exactly when its key is smaller.
/// The derived `Ord` matches the SQL: execution ids compare bytewise (`COLLATE "C"`),
/// a missing one sorts last (NULLS LAST), and a fee sorts after its fill.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct OrderKey {
    at: DateTime<Utc>,
    exec: ExecKey,
    is_fee: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ExecKey {
    Id(String),
    Missing,
}

impl OrderKey {
    fn new(at: DateTime<Utc>, exec: Option<&str>, is_fee: bool) -> Self {
        let exec = exec.map_or(ExecKey::Missing, |e| ExecKey::Id(e.to_string()));
        OrderKey { at, exec, is_fee }
    }

    fn exec(&self) -> Option<&str> {
        match &self.exec {
            ExecKey::Id(e) => Some(e),
            ExecKey::Missing => None,
        }
    }
}

/// A replayed position: the position math, its last ordered input, and the fill count.
#[derive(Default)]
struct Replayed {
    math: Option<PositionMath>,
    /// Last ordered input (fill, base fee, transfer). A new input must not sort before it.
    last: Option<OrderKey>,
    fills: usize,
}

/// Notes an ordered input. Rows arrive in canonical order, so the latest note is the last.
fn bump(acc: &mut HashMap<(Uuid, String), Replayed>, key: &(Uuid, String), at: OrderKey) {
    acc.entry(key.clone()).or_default().last = Some(at);
}

/// Folds canonical-ordered replay rows into one position per (portfolio, instrument).
fn replay(rows: &[sqlx::postgres::PgRow]) -> HashMap<(Uuid, String), Replayed> {
    let mut acc: HashMap<(Uuid, String), Replayed> = HashMap::new();
    for r in rows {
        let key = (r.get::<Uuid, _>("portfolio_id"), r.get::<String, _>("instrument_id"));
        let side = match r.get::<String, _>("side").as_str() {
            "buy" => OrderSide::Buy,
            _ => OrderSide::Sell,
        };
        let trade_at = OrderKey::new(
            r.get("trade_at"),
            r.get::<Option<String>, _>("execution_id").as_deref(),
            r.get("is_fee"),
        );
        let step: Box<dyn Fn(PositionMath) -> PositionMath> = match r.get::<String, _>("kind").as_str() {
            "transfer_out" => {
                let qty: f64 = r.get("qty");
                bump(&mut acc, &key, trade_at.clone());
                Box::new(move |p| p.reduce_at_cost(qty))
            }
            "reported_fill" => {
                let (qty, price): (f64, f64) = (r.get("qty"), r.get("price"));
                acc.entry(key.clone()).or_default().fills += 1;
                bump(&mut acc, &key, trade_at.clone());
                Box::new(move |p| p.apply_fill(side, qty, price))
            }
            "reported_fee" => {
                let amount: f64 = r.get("qty");
                let payload: serde_json::Value = r.get("payload_json");
                let effect = match payload["effect"].as_str() {
                    Some("Quote") => FeeEffect::Quote,
                    Some("Base") => FeeEffect::Base,
                    _ => continue,
                };
                if effect == FeeEffect::Base {
                    bump(&mut acc, &key, trade_at.clone());
                }
                Box::new(move |p| p.apply_fee(amount, effect))
            }
            "fee_out" => {
                let amount: f64 = r.get("qty");
                Box::new(move |p| p.apply_fee(-amount, FeeEffect::Quote))
            }
            "fee_in" | "funding" => {
                let amount: f64 = r.get("qty");
                Box::new(move |p| p.apply_fee(amount, FeeEffect::Quote))
            }
            "transfer_in" => {
                let (qty, price): (f64, f64) = (r.get("qty"), r.get("price"));
                bump(&mut acc, &key, trade_at.clone());
                Box::new(move |p| p.apply_fill(side, qty, price))
            }
            _ => {
                let payload: serde_json::Value = r.get("payload_json");
                let Ok(event) = serde_json::from_value::<OrderDomainEvent>(payload) else {
                    continue;
                };
                match event.payload {
                    OrderEventPayload::OrderPartiallyFilled { fill_qty, fill_price, .. }
                    | OrderEventPayload::OrderFilled { fill_qty, fill_price, .. } => {
                        acc.entry(key.clone()).or_default().fills += 1;
                        bump(&mut acc, &key, trade_at.clone());
                        Box::new(move |p| p.apply_fill(side, fill_qty, fill_price))
                    }
                    OrderEventPayload::OrderFeeCharged { amount, effect, .. } if effect != FeeEffect::Other => {
                        // A quote fee commutes, so only a base fee holds a place in the order.
                        if effect == FeeEffect::Base {
                            bump(&mut acc, &key, trade_at.clone());
                        }
                        Box::new(move |p| p.apply_fee(amount, effect))
                    }
                    _ => continue,
                }
            }
        };
        let entry = acc.entry(key).or_default();
        entry.math = Some(step(entry.math.unwrap_or(PositionMath::FLAT)));
    }
    acc
}

/// One position at a point in time, as the replay holds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Held {
    pub net_qty: f64,
    pub avg_cost: f64,
    pub realized_pnl: f64,
}

/// The positions of one portfolio just before `cutoff`, keyed by instrument id.
/// It runs the replay list and folds the inputs with a trade time before `cutoff`.
/// The list is ordered by trade time first, so these inputs are a prefix of it.
/// The statement uses [`as_of_many`]. This is the one-cutoff form.
#[allow(dead_code)]
pub async fn as_of(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    cutoff: DateTime<Utc>,
) -> Result<HashMap<String, Held>, sqlx::Error> {
    Ok(as_of_many(conn, portfolio_id, &[cutoff]).await?.remove(0))
}

/// Like [`as_of`] for several cutoffs. It runs the replay list once and folds one prefix per cutoff,
/// so all results come from the same rows. The result has one map per cutoff, in order.
pub async fn as_of_many(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    cutoffs: &[DateTime<Utc>],
) -> Result<Vec<HashMap<String, Held>>, sqlx::Error> {
    let rows = sqlx::query(&replay_sql())
        .bind(portfolio_id)
        .bind(None::<String>)
        .fetch_all(&mut *conn)
        .await?;
    Ok(cutoffs
        .iter()
        .map(|cutoff| {
            let n = rows.partition_point(|r| r.get::<DateTime<Utc>, _>("trade_at") < *cutoff);
            replay(&rows[..n])
                .into_iter()
                .filter_map(|((_, instrument_id), r)| {
                    let m = r.math?;
                    Some((instrument_id, Held { net_qty: m.net_qty, avg_cost: m.avg_cost, realized_pnl: m.realized_pnl }))
                })
                .collect()
        })
        .collect())
}

/// Serializes every writer of one (portfolio, instrument) position until the transaction ends.
/// It also works when the row does not exist yet, which FOR UPDATE cannot lock.
async fn lock_position(conn: &mut PgConnection, portfolio_id: Uuid, instrument_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text || '/' || $2, 0))")
        .bind(portfolio_id)
        .bind(instrument_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Locks every (portfolio, instrument) position in `portfolios` in one global sorted order.
/// Transactions that touch overlapping sets then cannot deadlock.
/// Later per-position locks in the same transaction are re-entrant no-ops.
pub async fn lock_positions(conn: &mut PgConnection, portfolios: &[Uuid], instrument_id: &str) -> Result<(), sqlx::Error> {
    let mut sorted = portfolios.to_vec();
    sorted.sort();
    sorted.dedup();
    for portfolio in sorted {
        lock_position(conn, portfolio, instrument_id).await?;
    }
    Ok(())
}

/// Locks the position with [`lock_position`] and reads the key of its last ordered input.
/// Returns None when the position is absent or legacy.
async fn lock_last_key(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
) -> Result<Option<OrderKey>, sqlx::Error> {
    lock_position(conn, portfolio_id, instrument_id).await?;
    let row: Option<(Option<DateTime<Utc>>, Option<String>, Option<bool>)> = sqlx::query_as(
        "SELECT last_trade_at, last_trade_exec, last_trade_is_fee FROM position \
         WHERE portfolio_id = $1 AND instrument_id = $2 FOR UPDATE",
    )
    .bind(portfolio_id)
    .bind(instrument_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.and_then(|(at, exec, is_fee)| Some(OrderKey::new(at?, exec.as_deref(), is_fee.unwrap_or(false)))))
}

/// Records the last ordered input of the position. None clears it.
async fn set_last_key(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
    key: Option<&OrderKey>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE position SET last_trade_at = $3, last_trade_exec = $4, last_trade_is_fee = $5 \
         WHERE portfolio_id = $1 AND instrument_id = $2",
    )
    .bind(portfolio_id)
    .bind(instrument_id)
    .bind(key.map(|k| k.at))
    .bind(key.and_then(|k| k.exec()))
    .bind(key.map(|k| k.is_fee))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// True when `key` sorts before the last input of the position. The position must then be replayed.
fn is_late(last: Option<&OrderKey>, key: &OrderKey) -> bool {
    last.is_some_and(|l| key < l)
}

/// Rebuilds one (portfolio, instrument) position from its booked inputs in canonical order.
/// It runs inside the caller's transaction and writes only the position row.
/// Returns the number of fills it replayed.
pub async fn rebuild_position(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
) -> Result<usize, sqlx::Error> {
    let started = std::time::Instant::now();
    let rows = sqlx::query(&replay_sql())
        .bind(portfolio_id)
        .bind(instrument_id)
        .fetch_all(&mut *conn)
        .await?;
    let replayed = replay(&rows).remove(&(portfolio_id, instrument_id.to_string())).unwrap_or_default();
    upsert(conn, portfolio_id, instrument_id, replayed.math.unwrap_or(PositionMath::FLAT)).await?;
    set_last_key(conn, portfolio_id, instrument_id, replayed.last.as_ref()).await?;
    tracing::info!(
        %portfolio_id,
        instrument_id,
        fills = replayed.fills,
        duration_ms = started.elapsed().as_secs_f64() * 1000.0,
        "position rebuilt in trade-time order"
    );
    Ok(replayed.fills)
}

/// Applies one fill to its position inside the caller's transaction.
/// It commits atomically with the order_state update and the event append.
/// The caller appends the event of the fill first.
/// A fill whose canonical key `(trade_time, execution_id)` sorts before the last input
/// of the position rebuilds the position in canonical order.
/// A fill that sorts after it applies incrementally.
/// Returns true when it rebuilt. The rebuild already includes every appended event,
/// so the caller applies no further fills of the same append.
#[allow(clippy::too_many_arguments)]
pub async fn persist_fill(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
    side: OrderSide,
    fill_qty: f64,
    fill_price: f64,
    trade_time: DateTime<Utc>,
    execution_id: &str,
) -> Result<bool, sqlx::Error> {
    let key = OrderKey::new(trade_time, Some(execution_id), false);
    if is_late(lock_last_key(conn, portfolio_id, instrument_id).await?.as_ref(), &key) {
        rebuild_position(conn, portfolio_id, instrument_id).await?;
        return Ok(true);
    }
    let next = load(conn, portfolio_id, instrument_id).await?.apply_fill(side, fill_qty, fill_price);
    upsert(conn, portfolio_id, instrument_id, next).await?;
    set_last_key(conn, portfolio_id, instrument_id, Some(&key)).await?;
    Ok(false)
}

/// Applies one venue fee to its position inside the caller's transaction.
/// The caller appends the event of the fee first.
/// An `Other` fee has no position effect and writes nothing.
/// A quote fee only changes realized P&L, so its place in the order does not matter.
/// A base fee changes quantity. It sits at the key of its fill.
/// A base fee that sorts before the last input of the position rebuilds the position.
/// Returns true when it rebuilt.
#[allow(clippy::too_many_arguments)]
pub async fn persist_fee(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
    order_id: Uuid,
    execution_id: Option<&str>,
    amount: f64,
    effect: FeeEffect,
) -> Result<bool, sqlx::Error> {
    if effect == FeeEffect::Other {
        return Ok(false);
    }
    let last = lock_last_key(conn, portfolio_id, instrument_id).await?;
    let mut fee_key = None;
    if effect == FeeEffect::Base {
        // A fee takes the trade time of its fill. A fee ahead of its fill sits at its own booking time.
        let at: DateTime<Utc> = sqlx::query_scalar(&format!("SELECT COALESCE({}, now())", fill_time_sql("$1", "$2")))
            .bind(order_id)
            .bind(execution_id)
            .fetch_one(&mut *conn)
            .await?;
        let key = OrderKey::new(at, execution_id, true);
        if is_late(last.as_ref(), &key) {
            rebuild_position(conn, portfolio_id, instrument_id).await?;
            return Ok(true);
        }
        fee_key = Some(key);
    }
    let next = load(conn, portfolio_id, instrument_id).await?.apply_fee(amount, effect);
    upsert(conn, portfolio_id, instrument_id, next).await?;
    // A quote fee holds no place in the order, so the last key stays.
    if let Some(key) = fee_key {
        set_last_key(conn, portfolio_id, instrument_id, Some(&key)).await?;
    }
    Ok(false)
}

/// Applies one funding share to its position inside the caller's transaction.
/// The caller inserts the `funding_share` row first.
/// Funding changes realized P&L only (like a quote fee), so its place in the order does not matter.
pub async fn persist_funding(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
    amount: f64,
) -> Result<(), sqlx::Error> {
    lock_position(conn, portfolio_id, instrument_id).await?;
    let next = load(conn, portfolio_id, instrument_id).await?.apply_fee(amount, FeeEffect::Quote);
    upsert(conn, portfolio_id, instrument_id, next).await
}

/// Like [`persist_fee`], for the fee of a reported fill, which has no order.
/// The caller inserts the `reported_fill` row first.
/// A base fee sits at the key `(trade_time, exec_id)` of its fill and rebuilds when late.
/// A quote fee commutes. An `Other` fee writes nothing.
/// Returns true when it rebuilt.
#[allow(clippy::too_many_arguments)]
pub async fn persist_reported_fee(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: &str,
    exec_id: &str,
    trade_time: DateTime<Utc>,
    amount: f64,
    effect: FeeEffect,
) -> Result<bool, sqlx::Error> {
    if effect == FeeEffect::Other {
        return Ok(false);
    }
    let last = lock_last_key(conn, portfolio_id, instrument_id).await?;
    let fee_key = (effect == FeeEffect::Base).then(|| OrderKey::new(trade_time, Some(exec_id), true));
    if fee_key.as_ref().is_some_and(|k| is_late(last.as_ref(), k)) {
        rebuild_position(conn, portfolio_id, instrument_id).await?;
        return Ok(true);
    }
    let next = load(conn, portfolio_id, instrument_id).await?.apply_fee(amount, effect);
    upsert(conn, portfolio_id, instrument_id, next).await?;
    if let Some(key) = fee_key {
        set_last_key(conn, portfolio_id, instrument_id, Some(&key)).await?;
    }
    Ok(false)
}

/// Allocation transfer of `qty` (> 0) of `instrument_id` from one portfolio to another at `price`.
/// It preserves cost and runs inside the caller's transaction.
/// The source reduces at cost and realizes no P&L.
/// The destination books at `price` through the normal fill logic.
/// The caller validates `qty <= |source net_qty|` and inserts the `allocation` row first.
/// The transfer sits at its own time (`now()`, the `created_at` of the row).
/// A side whose latest input is not older rebuilds from the log instead.
pub async fn persist_transfer(
    conn: &mut PgConnection,
    from_portfolio: Uuid,
    to_portfolio: Uuid,
    instrument_id: &str,
    side: OrderSide,
    qty: f64,
    price: f64,
) -> Result<(), sqlx::Error> {
    // Lock both sides in one order.
    // A caller with several transfers in one transaction locks them all first with lock_positions.
    // These locks then re-enter.
    lock_positions(conn, &[from_portfolio, to_portfolio], instrument_id).await?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT now()").fetch_one(&mut *conn).await?;
    let key = OrderKey::new(now, None, false);
    for (portfolio, out) in [(from_portfolio, true), (to_portfolio, false)] {
        if is_late(lock_last_key(conn, portfolio, instrument_id).await?.as_ref(), &key) {
            rebuild_position(conn, portfolio, instrument_id).await?;
            continue;
        }
        let p = load(conn, portfolio, instrument_id).await?;
        let next = if out { p.reduce_at_cost(qty) } else { p.apply_fill(side, qty, price) };
        upsert(conn, portfolio, instrument_id, next).await?;
        set_last_key(conn, portfolio, instrument_id, Some(&key)).await?;
    }
    Ok(())
}

/// Moves a quote fee of `amount` from one portfolio to another, in the caller's transaction.
/// It is the fee side of an allocation. The caller inserts the `allocation_fee` row first.
/// The source gets `apply_fee(-amount)`, the destination `apply_fee(amount)`.
/// A quote fee commutes, so the transfer holds no place in the order and the last key stays.
pub async fn persist_fee_transfer(
    conn: &mut PgConnection,
    from_portfolio: Uuid,
    to_portfolio: Uuid,
    instrument_id: &str,
    amount: f64,
) -> Result<(), sqlx::Error> {
    lock_positions(conn, &[from_portfolio, to_portfolio], instrument_id).await?;
    for (portfolio, signed) in [(from_portfolio, -amount), (to_portfolio, amount)] {
        let next = load(conn, portfolio, instrument_id).await?.apply_fee(signed, FeeEffect::Quote);
        upsert(conn, portfolio, instrument_id, next).await?;
    }
    Ok(())
}

/// Recovery and backfill. Rebuilds every position by replaying fills, fees and
/// allocation transfers in canonical (trade-time) order.
/// The late-fill rebuild uses the same order and inputs.
/// Repeated runs give the same result, because positions are derived data.
pub async fn rebuild_positions(pool: &PgPool) -> Result<usize, sqlx::Error> {
    rebuild_positions_scoped(pool, None).await
}

/// Boot backfill. If the position projection is empty, rebuilds it from the event log
/// and returns Some(rows written). Otherwise does nothing and returns None.
/// Boot calls it before anything that can book a fill starts.
/// Migration 0067 empties the table, so every row gets its trade-time key here.
pub async fn rebuild_if_empty(pool: &PgPool) -> Result<Option<usize>, sqlx::Error> {
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM position").fetch_one(pool).await?;
    if n > 0 {
        return Ok(None);
    }
    rebuild_positions(pool).await.map(Some)
}

/// Every (instrument_id, portfolio_id) with booked inputs.
/// Inputs are fills, fees, allocation transfers and reported fills.
/// `$1` limits it to one portfolio (NULL: all).
const INPUT_KEYS: &str = "SELECT os.instrument_id, os.portfolio_id FROM order_state os \
       WHERE ($1::uuid IS NULL OR os.portfolio_id = $1) \
         AND EXISTS (SELECT 1 FROM order_event e WHERE e.order_id = os.order_id \
                     AND e.event_type IN ('order_partially_filled', 'order_filled', 'order_fee_charged')) \
     UNION SELECT instrument_id, from_portfolio_id FROM allocation WHERE ($1::uuid IS NULL OR from_portfolio_id = $1) \
     UNION SELECT instrument_id, to_portfolio_id FROM allocation WHERE ($1::uuid IS NULL OR to_portfolio_id = $1) \
     UNION SELECT instrument_id, from_portfolio_id FROM allocation_fee WHERE ($1::uuid IS NULL OR from_portfolio_id = $1) \
     UNION SELECT instrument_id, to_portfolio_id FROM allocation_fee WHERE ($1::uuid IS NULL OR to_portfolio_id = $1) \
     UNION SELECT rf.instrument_id::text, COALESCE(rf.portfolio_id, s.portfolio_id) FROM reported_fill rf JOIN strategy s ON s.code = rf.strategy_code \
       WHERE ($1::uuid IS NULL OR COALESCE(rf.portfolio_id, s.portfolio_id) = $1) \
     UNION SELECT instrument_id, portfolio_id FROM funding_share WHERE ($1::uuid IS NULL OR portfolio_id = $1)";

/// Boot repair. Rebuilds every position that has booked inputs but no row.
/// For example, migration 0034 (public) merged two instruments and dropped their positions.
/// Returns the number of positions rebuilt.
/// Repeated runs give the same result, because positions are derived data.
/// It costs one query when there is nothing to do.
pub async fn rebuild_missing(pool: &PgPool) -> Result<usize, sqlx::Error> {
    rebuild_missing_scoped(pool, None).await
}

/// [`rebuild_missing`] limited to one portfolio (`Some`). A test uses it so that other tests cannot move it.
pub async fn rebuild_missing_scoped(pool: &PgPool, portfolio: Option<Uuid>) -> Result<usize, sqlx::Error> {
    let missing: Vec<(String, Uuid)> = sqlx::query_as(&format!(
        "SELECT k.instrument_id, k.portfolio_id FROM ({INPUT_KEYS}) k(instrument_id, portfolio_id) \
         WHERE NOT EXISTS (SELECT 1 FROM position p \
                            WHERE p.portfolio_id = k.portfolio_id AND p.instrument_id = k.instrument_id)"
    ))
    .bind(portfolio)
    .fetch_all(pool)
    .await?;
    for (instrument_id, portfolio_id) in &missing {
        let mut tx = pool.begin().await?;
        lock_position(&mut tx, *portfolio_id, instrument_id).await?;
        rebuild_position(&mut tx, *portfolio_id, instrument_id).await?;
        tx.commit().await?;
    }
    Ok(missing.len())
}

/// [`rebuild_positions`] limited to one portfolio (`Some`). Other portfolios stay unchanged.
/// `None` rebuilds everything.
///
/// It is safe against concurrent booking.
/// It takes the per-position advisory lock of the incremental path for every position it rewrites.
/// These are the existing rows plus every key with inputs.
/// The locks follow one (instrument, portfolio) order.
/// It then reads the inputs inside the transaction.
/// A position that first appears after the key list was taken is neither locked nor touched.
/// Its own writer maintains it.
pub async fn rebuild_positions_scoped(pool: &PgPool, portfolio: Option<Uuid>) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut keys: Vec<(String, Uuid)> = sqlx::query_as(
        &format!(
            "SELECT instrument_id, portfolio_id FROM position WHERE ($1::uuid IS NULL OR portfolio_id = $1) \
             UNION {INPUT_KEYS}"
        ),
    )
    .bind(portfolio)
    .fetch_all(&mut *tx)
    .await?;
    keys.sort();
    for (instrument_id, portfolio_id) in &keys {
        lock_position(&mut tx, *portfolio_id, instrument_id).await?;
    }
    let rows = sqlx::query(&replay_sql())
        .bind(portfolio)
        .bind(None::<String>)
        .fetch_all(&mut *tx)
        .await?;
    let acc = replay(&rows);

    let (instruments, portfolios): (Vec<String>, Vec<Uuid>) = keys.iter().cloned().unzip();
    sqlx::query(
        "DELETE FROM position p USING unnest($1::text[], $2::uuid[]) k(instrument_id, portfolio_id) \
         WHERE p.instrument_id = k.instrument_id AND p.portfolio_id = k.portfolio_id",
    )
    .bind(&instruments)
    .bind(&portfolios)
    .execute(&mut *tx)
    .await?;
    let locked: std::collections::HashSet<(Uuid, &str)> = keys.iter().map(|(i, p)| (*p, i.as_str())).collect();
    let mut written = 0;
    for ((portfolio_id, instrument_id), r) in &acc {
        if !locked.contains(&(*portfolio_id, instrument_id.as_str())) {
            continue;
        }
        let Some(p) = r.math else { continue };
        sqlx::query(
            "INSERT INTO position \
                (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl, \
                 last_trade_at, last_trade_exec, last_trade_is_fee) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(portfolio_id)
        .bind(instrument_id)
        .bind(p.net_qty)
        .bind(p.avg_cost)
        .bind(p.realized_pnl)
        .bind(r.last.as_ref().map(|k| k.at))
        .bind(r.last.as_ref().and_then(|k| k.exec()))
        .bind(r.last.as_ref().map(|k| k.is_fee))
        .execute(&mut *tx)
        .await?;
        written += 1;
    }
    tx.commit().await?;
    Ok(written)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::valuation::Step;
    use chrono::TimeZone;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
    }

    #[test]
    fn position_serializes_instrument_currency() {
        let p = Position {
            portfolio_id: Uuid::nil(),
            instrument_id: "42".into(),
            instrument_symbol: None,
            instrument_name: None,
            currency: "EUR".into(),
            net_qty: 1.0,
            avg_cost: 2.0,
            realized_pnl: crate::money::Converter::without_base().money(0.5, "EUR"),
            market_value: None,
            unrealized_pnl: None,
            day_pnl: None,
            updated_at: Utc::now(),
            marked: Marked::default(),
            other_fees: vec![],
        };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["currency"], "EUR");
        // the marked fields sit on the row itself
        assert!(json["mark"].is_null() && json["mark_delayed"] == false && json.get("marked").is_none());
        // money fields are Money objects, never bare numbers
        assert_eq!(json["realized_pnl"]["amount"], 0.5);
        assert_eq!(json["realized_pnl"]["currency"], "EUR");
        assert!(json["realized_pnl"]["base"].is_null() && json["market_value"].is_null());
    }

    /// Every money-like field of a position row, and of the totals, is a
    /// Money object (or the totals' base sums), never a bare number in some
    /// currency nobody names.
    #[test]
    fn position_money_fields_are_money_objects() {
        let fx = usd_fx();
        let m = mark_position(InstrumentClass::Spot, 2.0, 10.0, 1.0, &priced(12.0, Step::Mid, Some(11.0)));
        let p = row_fx(&fx, "EUR", 2.0, m, 1.0);
        let json = serde_json::to_value(&p).unwrap();
        for (k, v) in json.as_object().unwrap() {
            if crate::money::looks_like_money(k) {
                assert!(v.is_null() || v.get("amount").is_some() || v.is_array(), "{k} is a bare value: {v}");
            }
        }
        let b = &json["market_value"]["base"];
        assert_eq!(b["currency"], "USD");
        approx(b["amount"].as_f64().unwrap(), 24.0 * 1.1);
    }

    fn priced(price: f64, step: Step, prev_close: Option<f64>) -> Priced {
        Priced {
            valuation: Ladder::Priced {
                price,
                step,
                source: "DATABENTO".into(),
                delayed: false,
                as_of: Utc.with_ymd_and_hms(2026, 12, 4, 21, 0, 0).unwrap(),
                close_date: (step == Step::Close).then(|| NaiveDate::from_ymd_opt(2026, 12, 4).unwrap()),
                at_close: false,
            },
            prev_close,
        }
    }

    /// USD base with a EUR rate of 1.1 and no rate for anything else.
    fn usd_fx() -> crate::money::Converter {
        let rate = crate::money::Rate { rate: 1.1, as_of: Utc::now(), source: "EURUSD".into() };
        crate::money::Converter::new("USD".into(), HashMap::from([("EUR".to_string(), rate)]))
    }

    fn row(currency: &str, net_qty: f64, marked: Marked, realized: f64) -> Position {
        row_fx(&crate::money::Converter::without_base(), currency, net_qty, marked, realized)
    }

    fn row_fx(fx: &crate::money::Converter, currency: &str, net_qty: f64, marked: Marked, realized: f64) -> Position {
        let (realized_pnl, market_value, unrealized_pnl, day_pnl) = Position::money_fields(fx, currency, realized, &marked);
        Position {
            portfolio_id: Uuid::nil(),
            instrument_id: "1".into(),
            instrument_symbol: None,
            instrument_name: None,
            currency: currency.into(),
            net_qty,
            avg_cost: 10.0,
            realized_pnl,
            market_value,
            unrealized_pnl,
            day_pnl,
            updated_at: Utc::now(),
            marked,
            other_fees: vec![],
        }
    }

    #[test]
    fn position_valued_from_close_carries_its_step_and_date() {
        // 2 futures at 6000, multiplier 50, Friday's close 6010, Thursday's 6005
        let m = mark_position(InstrumentClass::Future, 2.0, 6000.0, 50.0, &priced(6010.0, Step::Close, Some(6005.0)));
        assert_eq!(m.mark, Some(6010.0));
        approx(m.market_value.unwrap(), 601000.0);
        approx(m.unrealized_pnl.unwrap(), 1000.0);
        approx(m.day_pnl.unwrap(), 500.0); // 5 points x 2 x 50
        assert_eq!(m.mark_step.as_deref(), Some("close"));
        assert_eq!(m.mark_source.as_deref(), Some("DATABENTO"));
        assert_eq!(m.mark_close_date, NaiveDate::from_ymd_opt(2026, 12, 4));
        assert_eq!(m.prev_close, Some(6005.0));
        assert!(m.no_price_reason.is_none());
    }

    #[test]
    fn no_price_position_has_no_value_and_a_reason() {
        let none = Priced { valuation: Ladder::NoPrice { reason: "no data source set up".into() }, prev_close: Some(9.0) };
        let m = mark_position(InstrumentClass::Spot, 3.0, 10.0, 1.0, &none);
        assert_eq!((m.mark, m.market_value, m.unrealized_pnl, m.day_pnl, m.mark_ts), (None, None, None, None, None));
        assert_eq!((m.mark_step, m.mark_source, m.mark_close_date), (None, None, None));
        assert_eq!(m.no_price_reason.as_deref(), Some("no data source set up"));
        // the baseline is still reported
        assert_eq!(m.prev_close, Some(9.0));
    }

    #[test]
    fn totals_skip_unpriced_and_count_them() {
        let a = mark_position(InstrumentClass::Spot, 2.0, 10.0, 1.0, &priced(12.0, Step::Mid, Some(11.0)));
        let b = mark_position(InstrumentClass::Spot, -1.0, 10.0, 1.0, &priced(8.0, Step::Last, None));
        let none = Priced { valuation: Ladder::NoPrice { reason: "no quote and no close".into() }, prev_close: None };
        let c = mark_position(InstrumentClass::Spot, 5.0, 10.0, 1.0, &none);
        let flat = mark_position(InstrumentClass::Spot, 0.0, 0.0, 1.0, &none);
        let eur = mark_position(InstrumentClass::Spot, 1.0, 10.0, 1.0, &priced(20.0, Step::Close, Some(19.0)));
        let rows = [row("USD", 2.0, a, 1.0), row("USD", -1.0, b, 0.0), row("USD", 5.0, c, 2.0), row("USD", 0.0, flat, 4.0), row("EUR", 1.0, eur, 0.0)];
        let t = totals(&rows, None);
        assert_eq!((t.positions, t.unpriced), (5, 1));
        assert!(t.base.is_none() && t.base_currency.is_none());
        let usd = &t.currencies[0];
        assert_eq!((usd.currency.as_str(), usd.positions, usd.open, usd.unpriced, usd.day_pnl_missing), ("USD", 4, 3, 1, 2));
        approx(usd.realized_pnl, 7.0);
        approx(usd.market_value, 24.0 - 8.0);
        approx(usd.gross_exposure, 32.0);
        approx(usd.unrealized_pnl, 4.0 + 2.0);
        approx(usd.day_pnl, 2.0);
        let eur = &t.currencies[1];
        assert_eq!((eur.currency.as_str(), eur.positions, eur.open, eur.unpriced), ("EUR", 1, 1, 0));
        approx(eur.market_value, 20.0);
        approx(eur.day_pnl, 1.0);
    }

    /// Base totals add every row's base amount and leave out, and count, what
    /// has no value or no rate.
    #[test]
    fn base_totals_convert_and_leave_out_what_has_no_rate() {
        let fx = usd_fx();
        let usd = mark_position(InstrumentClass::Spot, 2.0, 10.0, 1.0, &priced(12.0, Step::Mid, Some(11.0)));
        let eur = mark_position(InstrumentClass::Spot, 1.0, 10.0, 1.0, &priced(20.0, Step::Close, None));
        let chf = mark_position(InstrumentClass::Spot, 3.0, 10.0, 1.0, &priced(11.0, Step::Mid, Some(10.0)));
        let none = Priced { valuation: Ladder::NoPrice { reason: "no quote".into() }, prev_close: None };
        let unpriced = mark_position(InstrumentClass::Spot, 1.0, 10.0, 1.0, &none);
        let rows = [
            row_fx(&fx, "USD", 2.0, usd, 1.0),
            row_fx(&fx, "EUR", 1.0, eur, 2.0),
            row_fx(&fx, "CHF", 3.0, chf, 5.0),
            row_fx(&fx, "USD", 1.0, unpriced, 0.0),
        ];
        let t = totals(&rows, Some("USD"));
        let b = t.base.unwrap();
        approx(b.market_value, 24.0 + 20.0 * 1.1);
        approx(b.gross_exposure, 24.0 + 22.0);
        approx(b.unrealized_pnl, 4.0 + 10.0 * 1.1);
        approx(b.day_pnl, 2.0);
        approx(b.realized_pnl, 1.0 + 2.0 * 1.1);
        // CHF has no rate; the USD row has no price; EUR has no previous close.
        assert_eq!((b.value_missing, b.day_pnl_missing, b.realized_missing, b.unconverted), (2, 3, 1, 1));
        assert_eq!(t.base_currency.as_deref(), Some("USD"));
    }

    #[test] fn quote_fee_reduces_realized() { let p = PositionMath { net_qty: 1.0, avg_cost: 100.0, realized_pnl: 5.0 }.apply_fee(1.5, FeeEffect::Quote); approx(p.realized_pnl, 3.5); approx(p.net_qty, 1.0); }
    #[test] fn rebate_increases_realized() { approx(PositionMath::FLAT.apply_fee(-0.2, FeeEffect::Quote).realized_pnl, 0.2); }
    #[test] fn base_fee_shrinks_long_at_cost() { let p = PositionMath { net_qty: 1.0, avg_cost: 64000.0, realized_pnl: 0.0 }.apply_fee(0.001, FeeEffect::Base); approx(p.net_qty, 0.999); approx(p.avg_cost, 64000.0); approx(p.realized_pnl, 0.0); }
    #[test] fn base_fee_on_short_grows_the_short() { approx(PositionMath { net_qty: -2.0, avg_cost: 10.0, realized_pnl: 0.0 }.apply_fee(0.5, FeeEffect::Base).net_qty, -2.5); }
    #[test] fn base_fee_when_flat_leaves_a_residual() { let p = PositionMath::FLAT.apply_fee(0.001, FeeEffect::Base); approx(p.net_qty, -0.001); approx(p.avg_cost, 0.0); }
    #[test] fn base_rebate_increases_quantity() { approx(PositionMath { net_qty: 1.0, avg_cost: 10.0, realized_pnl: 0.0 }.apply_fee(-0.001, FeeEffect::Base).net_qty, 1.001); }
    #[test] fn base_fee_may_cross_zero() { let p = PositionMath { net_qty: 0.0005, avg_cost: 10.0, realized_pnl: 0.0 }.apply_fee(0.001, FeeEffect::Base); approx(p.net_qty, -0.0005); approx(p.avg_cost, 10.0); }
    #[test] fn other_fee_changes_nothing() { let p = PositionMath { net_qty: 1.0, avg_cost: 1.0, realized_pnl: 1.0 }; assert_eq!(p.apply_fee(3.0, FeeEffect::Other), p); }

    #[test]
    fn open_long() {
        let p = PositionMath::FLAT.apply_fill(OrderSide::Buy, 100.0, 10.0);
        approx(p.net_qty, 100.0);
        approx(p.avg_cost, 10.0);
        approx(p.realized_pnl, 0.0);
    }

    #[test]
    fn value_long_option_scales_by_contract_size() {
        // 1 contract, paid 2.00, now marked 3.28 -> +1.28 x 100.
        let v = value(InstrumentClass::Option, 1.0, 2.00, 100.0, 3.28);
        approx(v.market_value, 328.0);
        approx(v.unrealized_pnl, 128.0);
    }

    #[test]
    fn value_short_is_signed_correct() {
        // Short 1 contract at 3.00; mark falls to 2.00 -> the short PROFITS.
        let v = value(InstrumentClass::Option, -1.0, 3.00, 100.0, 2.00);
        approx(v.market_value, -200.0); // liability
        approx(v.unrealized_pnl, 100.0); // gain
    }

    #[test]
    fn value_short_loses_when_mark_rises() {
        let v = value(InstrumentClass::Option, -1.0, 3.00, 100.0, 4.00);
        approx(v.unrealized_pnl, -100.0);
    }

    #[test]
    fn value_spot_uses_unit_contract_size() {
        // 0.1 SOL bought at 100, marked 150.
        let v = value(InstrumentClass::Spot, 0.1, 100.0, 1.0, 150.0);
        approx(v.market_value, 15.0);
        approx(v.unrealized_pnl, 5.0);
    }

    #[test]
    fn value_at_cost_is_flat() {
        let v = value(InstrumentClass::Spot, 10.0, 42.0, 1.0, 42.0);
        approx(v.unrealized_pnl, 0.0);
    }

    #[test]
    fn future_values_with_multiplier() {
        // 2 contracts at 6000, multiplier 50, marked 6010 -> +10 x 2 x 50.
        let v = value(InstrumentClass::Future, 2.0, 6000.0, 50.0, 6010.0);
        approx(v.market_value, 601000.0);
        approx(v.unrealized_pnl, 1000.0);
    }

    #[test]
    fn instrument_class_from_db_maps_known_codes() {
        assert_eq!(InstrumentClass::from_db("SPOT"), InstrumentClass::Spot);
        assert_eq!(InstrumentClass::from_db("FUTURE"), InstrumentClass::Future);
        assert_eq!(InstrumentClass::from_db("OPTION"), InstrumentClass::Option);
        assert_eq!(InstrumentClass::from_db("PERPETUAL"), InstrumentClass::Perpetual);
        assert_eq!(InstrumentClass::from_db("STOCK"), InstrumentClass::Other);
        assert_eq!(InstrumentClass::from_db(""), InstrumentClass::Other);
    }

    #[test]
    fn add_to_long_blends_cost() {
        let p = PositionMath::FLAT
            .apply_fill(OrderSide::Buy, 100.0, 10.0)
            .apply_fill(OrderSide::Buy, 100.0, 12.0);
        approx(p.net_qty, 200.0);
        approx(p.avg_cost, 11.0); // (100*10 + 100*12)/200
        approx(p.realized_pnl, 0.0);
    }

    #[test]
    fn partial_close_realizes_pnl_keeps_cost() {
        let p = PositionMath::FLAT
            .apply_fill(OrderSide::Buy, 100.0, 10.0)
            .apply_fill(OrderSide::Sell, 40.0, 15.0);
        approx(p.net_qty, 60.0);
        approx(p.avg_cost, 10.0); // unchanged on reduce
        approx(p.realized_pnl, 200.0); // 40 * (15 - 10)
    }

    #[test]
    fn full_close_goes_flat() {
        let p = PositionMath::FLAT
            .apply_fill(OrderSide::Buy, 100.0, 10.0)
            .apply_fill(OrderSide::Sell, 100.0, 9.0);
        approx(p.net_qty, 0.0);
        approx(p.avg_cost, 0.0);
        approx(p.realized_pnl, -100.0); // 100 * (9 - 10)
    }

    #[test]
    fn flip_long_to_short_opens_remainder_at_fill() {
        let p = PositionMath::FLAT
            .apply_fill(OrderSide::Buy, 100.0, 10.0)
            .apply_fill(OrderSide::Sell, 150.0, 12.0);
        approx(p.net_qty, -50.0); // flipped short
        approx(p.avg_cost, 12.0); // remainder at fill price
        approx(p.realized_pnl, 200.0); // closed 100 * (12 - 10)
    }

    #[test]
    fn open_short_then_cover_for_profit() {
        let p = PositionMath::FLAT
            .apply_fill(OrderSide::Sell, 100.0, 20.0)
            .apply_fill(OrderSide::Buy, 100.0, 18.0);
        approx(p.net_qty, 0.0);
        approx(p.avg_cost, 0.0);
        approx(p.realized_pnl, 200.0); // short: 100 * (18 - 20) * sign(-1) = +200
    }

    #[test]
    fn reduce_at_cost_preserves_cost_and_pnl() {
        let long = PositionMath { net_qty: 100.0, avg_cost: 10.0, realized_pnl: 5.0 };
        let r = long.reduce_at_cost(40.0);
        approx(r.net_qty, 60.0);
        approx(r.avg_cost, 10.0); // unchanged
        approx(r.realized_pnl, 5.0); // unchanged — conduit, no P&L
    }

    #[test]
    fn reduce_short_and_to_flat() {
        let short = PositionMath { net_qty: -100.0, avg_cost: 20.0, realized_pnl: 0.0 };
        approx(short.reduce_at_cost(30.0).net_qty, -70.0);
        let flat = short.reduce_at_cost(100.0);
        approx(flat.net_qty, 0.0);
        approx(flat.avg_cost, 0.0); // cost cleared when flat
    }

    #[test]
    fn transfer_round_trip_buy_block() {
        // Staging long 1000 @ 10; allocate 600 to a flat fund at the block price.
        let staging = PositionMath { net_qty: 1000.0, avg_cost: 10.0, realized_pnl: 0.0 };
        let fund = PositionMath::FLAT;
        let staging_after = staging.reduce_at_cost(600.0);
        let fund_after = fund.apply_fill(OrderSide::Buy, 600.0, 10.0);
        approx(staging_after.net_qty, 400.0);
        approx(staging_after.realized_pnl, 0.0); // no P&L on the conduit
        approx(fund_after.net_qty, 600.0);
        approx(fund_after.avg_cost, 10.0); // booked at the block price
        approx(fund_after.realized_pnl, 0.0); // adding -> no P&L
    }

    /// Trade-time ordering against a live DB. Each test seeds its own portfolio.
    pub(crate) mod db {
        use super::super::*;
        use chrono::Duration;
        use crate::domain::orders::events::OrderEventType;
        use crate::domain::orders::state::OrderStatus;
        use crate::event_store::{NewOrderEvent, OrderEventStore};
        use crate::execution::tests::{remove_seeded, seeded_order};
        use crate::handlers::tests::test_pool;

        const EPS: f64 = 1e-9;

        /// One portfolio/instrument with a buy order and a sell order on it.
        pub(crate) struct Book { pub(crate) buy: Uuid, pub(crate) sell: Uuid, pub(crate) portfolio: Uuid, pub(crate) instrument: String }

        pub(crate) async fn book(pool: &PgPool) -> Book {
            let (buy, portfolio, instrument) = seeded_order(pool, 0).await;
            sqlx::query("UPDATE order_state SET side = 'buy' WHERE order_id = $1").bind(buy).execute(pool).await.unwrap();
            let sell = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO order_state SELECT (jsonb_populate_record(NULL::order_state, to_jsonb(os) || \
                 jsonb_build_object('order_id', $2::uuid, 'side', 'sell', 'client_order_id', $2::text))).* \
                 FROM order_state os WHERE order_id = $1",
            )
            .bind(buy).bind(sell).execute(pool).await.expect("seed sell order");
            Book { buy, sell, portfolio, instrument }
        }

        pub(crate) async fn drop_book(pool: &PgPool, b: &Book) {
            for sql in [
                "DELETE FROM allocation WHERE order_id = ANY($1)",
                "DELETE FROM kafka_outbox WHERE global_position IN (SELECT global_position FROM order_event WHERE order_id = ANY($1))",
            ] {
                sqlx::query(sql).bind(vec![b.buy, b.sell]).execute(pool).await.expect(sql);
            }
            sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(b.sell).execute(pool).await.unwrap();
            remove_seeded(pool, b.buy).await;
        }

        async fn append(
            pool: &PgPool,
            tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
            order_id: Uuid,
            event_type: OrderEventType,
            payload: OrderEventPayload,
            at: Option<DateTime<Utc>>,
        ) {
            let version: i64 = sqlx::query_scalar("SELECT version FROM order_state WHERE order_id = $1 FOR UPDATE")
                .bind(order_id).fetch_one(&mut **tx).await.unwrap();
            let event = OrderDomainEvent {
                event_id: Uuid::new_v4().to_string(),
                event_type,
                order_id: order_id.to_string(),
                timestamp: Utc::now(),
                actor: "test".into(),
                occurred_at: at,
                payload,
                version: version + 1,
                status_after: OrderStatus::PartiallyFilled,
            };
            let new = NewOrderEvent {
                event_id: event.event_id.clone(),
                event_type: event.event_type.as_str().to_string(),
                actor: "test".into(),
                payload: serde_json::to_value(&event).unwrap(),
                correlation_id: None,
                causation_id: None,
                schema_version: 0,
                occurred_at: at,
            };
            OrderEventStore::new(pool.clone()).append_events_in_tx(tx, order_id, version, &[new]).await.expect("append");
            sqlx::query("UPDATE order_state SET version = version + 1 WHERE order_id = $1")
                .bind(order_id).execute(&mut **tx).await.unwrap();
        }

        /// Book one fill the way the callers do: append the event, then the position.
        pub(crate) async fn fill(pool: &PgPool, b: &Book, side: OrderSide, exec: &str, qty: f64, price: f64, at: DateTime<Utc>) -> bool {
            let order = if side == OrderSide::Buy { b.buy } else { b.sell };
            let mut tx = pool.begin().await.unwrap();
            let payload = OrderEventPayload::OrderPartiallyFilled {
                execution_id: exec.into(), fill_qty: qty, fill_price: price, cum_qty: qty, leaves_qty: 0.0, avg_px: price, venue: "TEST".into(),
            };
            append(pool, &mut tx, order, OrderEventType::OrderPartiallyFilled, payload, Some(at)).await;
            let rebuilt = persist_fill(&mut tx, b.portfolio, &b.instrument, side, qty, price, at, exec).await.expect("persist fill");
            tx.commit().await.unwrap();
            rebuilt
        }

        /// Book one fee on `exec`'s fill (event first, then the position).
        pub(crate) async fn fee(pool: &PgPool, b: &Book, side: OrderSide, exec: &str, amount: f64, effect: FeeEffect) -> bool {
            let order = if side == OrderSide::Buy { b.buy } else { b.sell };
            let mut tx = pool.begin().await.unwrap();
            let payload = OrderEventPayload::OrderFeeCharged {
                fee_id: Uuid::new_v4().to_string(), execution_id: Some(exec.into()), amount, currency: "X".into(), effect,
            };
            append(pool, &mut tx, order, OrderEventType::OrderFeeCharged, payload, None).await;
            let rebuilt = persist_fee(&mut tx, b.portfolio, &b.instrument, order, Some(exec), amount, effect).await.expect("persist fee");
            tx.commit().await.unwrap();
            rebuilt
        }

        pub(crate) async fn pos(pool: &PgPool, portfolio: Uuid, instrument: &str) -> (f64, f64, f64) {
            sqlx::query_as(
                "SELECT net_qty::float8, avg_cost::float8, realized_pnl::float8 FROM position \
                 WHERE portfolio_id = $1 AND instrument_id = $2")
                .bind(portfolio).bind(instrument).fetch_optional(pool).await.unwrap().unwrap_or((0.0, 0.0, 0.0))
        }

        fn close(got: (f64, f64, f64), want: PositionMath, ctx: &str) {
            let ok = (got.0 - want.net_qty).abs() < EPS
                && (got.1 - want.avg_cost).abs() < EPS
                && (got.2 - want.realized_pnl).abs() < EPS;
            assert!(ok, "{ctx}: got {got:?}, want {want:?}");
        }

        pub(crate) fn t(secs: i64) -> DateTime<Utc> {
            DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z").unwrap().with_timezone(&Utc) + Duration::seconds(secs)
        }

        fn permutations(n: usize) -> Vec<Vec<usize>> {
            if n == 0 {
                return vec![vec![]];
            }
            let mut out = Vec::new();
            for p in permutations(n - 1) {
                for i in 0..=p.len() {
                    let mut q = p.clone();
                    q.insert(i, n - 1);
                    out.push(q);
                }
            }
            out
        }

        #[derive(Clone, Copy, Debug)]
        enum Input {
            Fill(usize),
            Fee(usize),
            Transfer,
        }

        /// Record an allocation of `qty` from the block to `fund` at `price` and
        /// transfer it (row first, then the positions), as create_allocations does.
        pub(crate) async fn allocate(pool: &PgPool, b: &Book, fund: Uuid, qty: f64, price: f64) {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO allocation (order_id, from_portfolio_id, to_portfolio_id, instrument_id, qty, price) \
                 VALUES ($1, $2, $3, $4, $5, $6)")
                .bind(b.buy).bind(b.portfolio).bind(fund).bind(&b.instrument).bind(qty).bind(price)
                .execute(&mut *tx).await.unwrap();
            persist_transfer(&mut tx, b.portfolio, fund, &b.instrument, OrderSide::Buy, qty, price).await.unwrap();
            tx.commit().await.unwrap();
        }

        /// Insert an `allocation` row at `at`. It moves no position.
        pub(crate) async fn allocate_row_free(pool: &PgPool, b: &Book, fund: Uuid, qty: f64, price: f64, at: DateTime<Utc>) {
            sqlx::query(
                "INSERT INTO allocation (order_id, from_portfolio_id, to_portfolio_id, instrument_id, qty, price, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)")
                .bind(b.buy).bind(b.portfolio).bind(fund).bind(&b.instrument).bind(qty).bind(price).bind(at)
                .execute(pool).await.unwrap();
        }

        pub(crate) async fn new_fund(pool: &PgPool) -> Uuid {
            new_fund_with(pool, Uuid::new_v4()).await
        }

        pub(crate) async fn new_fund_with(pool: &PgPool, fund: Uuid) -> Uuid {
            sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
                .bind(fund).bind(format!("ZZFUND{}", fund.simple())).execute(pool).await.unwrap();
            fund
        }

        /// Two allocations in flight at once, P → {F1, F2} and F2 → P, the way
        /// create_allocations runs them (all positions locked up front, then one
        /// transfer per split). F2 sorts below P, so per-pair locking alone would
        /// deadlock: A holds P waiting for F2 while B holds F2 waiting for P.
        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn concurrent_crossing_allocations_do_not_deadlock() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "b0", 4.0, 100.0, t(1)).await;
            let f1 = new_fund(&pool).await;
            let f2 = new_fund_with(&pool, Uuid::from_u128(rand_low())).await;
            assert!(f2 < b.portfolio);
            let p = b.portfolio;
            let inst = b.instrument.clone();
            let a = {
                let (pool, inst) = (pool.clone(), inst.clone());
                async move {
                    let mut tx = pool.begin().await?;
                    lock_positions(&mut tx, &[f1, f2, p], &inst).await?;
                    persist_transfer(&mut tx, p, f1, &inst, OrderSide::Buy, 1.0, 100.0).await?;
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    persist_transfer(&mut tx, p, f2, &inst, OrderSide::Buy, 1.0, 100.0).await?;
                    tx.commit().await
                }
            };
            let bb = {
                let (pool, inst) = (pool.clone(), inst.clone());
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    let mut tx = pool.begin().await?;
                    lock_positions(&mut tx, &[p, f2], &inst).await?;
                    persist_transfer(&mut tx, f2, p, &inst, OrderSide::Buy, 1.0, 100.0).await?;
                    tx.commit().await
                }
            };
            let (ra, rb): (Result<(), sqlx::Error>, Result<(), sqlx::Error>) = tokio::join!(a, bb);
            for f in [f1, f2] {
                sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(f).execute(&pool).await.unwrap();
                sqlx::query("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1").bind(f).execute(&pool).await.unwrap();
                sqlx::query("DELETE FROM portfolio WHERE id = $1").bind(f).execute(&pool).await.unwrap();
            }
            drop_book(&pool, &b).await;
            ra.expect("allocation P → F1, F2");
            rb.expect("allocation F2 → P");
        }

        fn rand_low() -> u128 {
            (Uuid::new_v4().as_u128() >> 8) & 0x0000_ffff_ffff_ffff_ffff_ffff_ffff_ffff
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn base_fee_on_newest_fill_does_not_rebuild() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "e1", 1.0, 100.0, t(1)).await;
            fill(&pool, &b, OrderSide::Buy, "e2", 1.0, 110.0, t(2)).await;
            let newest = fee(&pool, &b, OrderSide::Buy, "e2", 0.01, FeeEffect::Base).await;
            let older = fee(&pool, &b, OrderSide::Buy, "e1", 0.01, FeeEffect::Base).await;
            let got = pos(&pool, b.portfolio, &b.instrument).await;
            drop_book(&pool, &b).await;
            assert!(!newest, "a base fee on the newest fill applies incrementally");
            assert!(older, "a base fee on an older fill rebuilds");
            let want = PositionMath::FLAT
                .apply_fill(OrderSide::Buy, 1.0, 100.0)
                .apply_fee(0.01, FeeEffect::Base)
                .apply_fill(OrderSide::Buy, 1.0, 110.0)
                .apply_fee(0.01, FeeEffect::Base);
            close(got, want, "fees in trade-time order");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn equal_time_fill_with_larger_exec_id_stays_incremental() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "x-a", 1.0, 100.0, t(2)).await;
            let larger = fill(&pool, &b, OrderSide::Buy, "x-b", 1.0, 100.0, t(2)).await;
            let smaller = fill(&pool, &b, OrderSide::Buy, "x-0", 1.0, 100.0, t(2)).await;
            drop_book(&pool, &b).await;
            assert!(!larger, "sorts after the last input: incremental");
            assert!(smaller, "sorts before the last input: rebuild");
        }

        pub(crate) async fn drop_fund(pool: &PgPool, b: &Book, fund: Uuid) {
            sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(b.buy).execute(pool).await.unwrap();
            sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(fund).execute(pool).await.unwrap();
            sqlx::query("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1").bind(fund).execute(pool).await.unwrap();
            sqlx::query("DELETE FROM portfolio WHERE id = $1").bind(fund).execute(pool).await.unwrap();
        }

        /// Every arrival order of the fills, with the fees and one allocation transfer
        /// as independent arrivals placed at varying positions (a fee ahead of its fill,
        /// a fee after later fills, the transfer anywhere), ends at the position the
        /// trade-time order gives.
        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn any_arrival_order_gives_the_same_position() {
            use OrderSide::{Buy, Sell};
            let pool = test_pool().await;
            // in trade-time order: open long, add, flip short through zero, then an
            // equal-time pair (e4 sorts before e5) that flips back long and trims
            let fills = [
                (Buy, "e1", 2.0, 100.0, t(1)),
                (Buy, "e2", 1.0, 110.0, t(2)),
                (Sell, "e3", 4.0, 120.0, t(3)),
                (Buy, "e4", 3.0, 90.0, t(4)),
                (Sell, "e5", 1.0, 95.0, t(4)),
            ];
            // fees on fills e2 (base), e3 (quote), e4 (base)
            let fees = [(1, 0.01, FeeEffect::Base), (2, 0.5, FeeEffect::Quote), (3, 0.02, FeeEffect::Base)];
            let (xfer_qty, xfer_px) = (0.5, 100.0); // block → fund, booked now: after every fill
            let mut want = PositionMath::FLAT;
            for (i, (side, _, qty, price, _)) in fills.iter().enumerate() {
                want = want.apply_fill(*side, *qty, *price);
                for (on, amount, effect) in fees {
                    if on == i {
                        want = want.apply_fee(amount, effect);
                    }
                }
            }
            want = want.reduce_at_cost(xfer_qty);
            let fund_want = PositionMath::FLAT.apply_fill(Buy, xfer_qty, xfer_px);

            let mut failures = Vec::new();
            for (k, perm) in permutations(fills.len()).into_iter().enumerate() {
                let mut arrivals: Vec<Input> = perm.iter().map(|&i| Input::Fill(i)).collect();
                // spread the other inputs over every slot as k varies
                for (j, _) in fees.iter().enumerate() {
                    let slot = (k / (j + 1) + j * 2) % (arrivals.len() + 1);
                    arrivals.insert(slot, Input::Fee(j));
                }
                let slot = (k * 7) % (arrivals.len() + 1);
                arrivals.insert(slot, Input::Transfer);

                let b = book(&pool).await;
                let fund = new_fund(&pool).await;
                for input in &arrivals {
                    match *input {
                        Input::Fill(i) => {
                            let (side, exec, qty, price, at) = fills[i];
                            fill(&pool, &b, side, exec, qty, price, at).await;
                        }
                        Input::Fee(j) => {
                            let (on, amount, effect) = fees[j];
                            let (side, exec, ..) = fills[on];
                            fee(&pool, &b, side, exec, amount, effect).await;
                        }
                        Input::Transfer => allocate(&pool, &b, fund, xfer_qty, xfer_px).await,
                    }
                }
                let got = pos(&pool, b.portfolio, &b.instrument).await;
                let fund_got = pos(&pool, fund, &b.instrument).await;
                drop_fund(&pool, &b, fund).await;
                drop_book(&pool, &b).await;
                let near = |g: (f64, f64, f64), w: PositionMath| {
                    (g.0 - w.net_qty).abs() < EPS && (g.1 - w.avg_cost).abs() < EPS && (g.2 - w.realized_pnl).abs() < EPS
                };
                if !near(got, want) || !near(fund_got, fund_want) {
                    failures.push(format!("{arrivals:?}: block {got:?} fund {fund_got:?}"));
                }
            }
            assert!(failures.is_empty(), "want {want:?}; {} of 120 differ, e.g. {:?}", failures.len(), failures.first());
        }

        async fn held_now(pool: &PgPool, portfolio: Uuid, at: DateTime<Utc>) -> HashMap<String, Held> {
            let mut conn = pool.acquire().await.unwrap();
            as_of(&mut conn, portfolio, at).await.unwrap()
        }

        fn same(h: &Held, got: (f64, f64, f64)) -> bool {
            (h.net_qty - got.0).abs() < EPS && (h.avg_cost - got.1).abs() < EPS && (h.realized_pnl - got.2).abs() < EPS
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn as_of_now_equals_live_and_cuts_at_the_time() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "a1", 2.0, 100.0, t(1)).await;
            fill(&pool, &b, OrderSide::Sell, "a2", 1.0, 110.0, t(2)).await;
            fee(&pool, &b, OrderSide::Buy, "a1", 0.01, FeeEffect::Base).await;
            let live = pos(&pool, b.portfolio, &b.instrument).await;
            let now = held_now(&pool, b.portfolio, Utc::now() + Duration::hours(1)).await;
            let before_second = held_now(&pool, b.portfolio, t(2)).await;
            let before_all = held_now(&pool, b.portfolio, t(1)).await;
            drop_book(&pool, &b).await;
            assert!(same(&now[&b.instrument], live), "now {:?} live {live:?}", now[&b.instrument]);
            // the cut is strict: the fill at t(2) is out, the base fee of a1 is in
            let h = before_second[&b.instrument];
            assert!((h.net_qty - 1.99).abs() < EPS && h.realized_pnl == 0.0, "{h:?}");
            assert!(before_all.is_empty());
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn two_prefixes_of_one_replay_equal_two_as_of_calls() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "p1", 2.0, 100.0, t(1)).await;
            fill(&pool, &b, OrderSide::Sell, "p2", 1.0, 110.0, t(5)).await;
            fill(&pool, &b, OrderSide::Buy, "p3", 3.0, 90.0, t(9)).await;
            let cuts = [t(3), t(7), t(20)];
            let mut conn = pool.acquire().await.unwrap();
            let many = as_of_many(&mut conn, b.portfolio, &cuts).await.unwrap();
            let mut single = Vec::new();
            for c in cuts {
                single.push(as_of(&mut conn, b.portfolio, c).await.unwrap());
            }
            drop(conn);
            drop_book(&pool, &b).await;
            assert_eq!(many, single);
            assert!((many[0][&b.instrument].net_qty - 2.0).abs() < EPS);
            assert!((many[1][&b.instrument].realized_pnl - 10.0).abs() < EPS);
            assert!((many[2][&b.instrument].net_qty - 4.0).abs() < EPS);
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn as_of_includes_allocation_and_fee_transfers_in_time_order() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let fund = new_fund(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "f1", 4.0, 100.0, t(1)).await;
            let fee_id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO order_fee (order_id, fee_id, portfolio_id, instrument_id, amount, currency, effect) \
                 VALUES ($1, $2, $3, $4, 0.5, 'USD', 'quote')")
                .bind(b.buy).bind(&fee_id).bind(b.portfolio).bind(&b.instrument).execute(&pool).await.unwrap();
            fee(&pool, &b, OrderSide::Buy, "f1", 0.5, FeeEffect::Quote).await;
            allocate(&pool, &b, fund, 1.0, 100.0).await;
            let mut tx = pool.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO allocation_fee (order_id, fee_id, to_portfolio_id, from_portfolio_id, instrument_id, amount, currency) \
                 VALUES ($1, $2, $3, $4, $5, 0.25, 'USD')")
                .bind(b.buy).bind(&fee_id).bind(fund).bind(b.portfolio).bind(&b.instrument).execute(&mut *tx).await.unwrap();
            persist_fee_transfer(&mut tx, b.portfolio, fund, &b.instrument, 0.25).await.unwrap();
            tx.commit().await.unwrap();
            let later = Utc::now() + Duration::hours(1);
            let (block_live, fund_live) = (pos(&pool, b.portfolio, &b.instrument).await, pos(&pool, fund, &b.instrument).await);
            let block = held_now(&pool, b.portfolio, later).await;
            let fund_held = held_now(&pool, fund, later).await;
            let block_early = held_now(&pool, b.portfolio, t(5)).await;
            let fund_early = held_now(&pool, fund, t(5)).await;
            sqlx::query("DELETE FROM allocation_fee WHERE order_id = $1").bind(b.buy).execute(&pool).await.unwrap();
            drop_fund(&pool, &b, fund).await;
            drop_book(&pool, &b).await;
            assert!(same(&block[&b.instrument], block_live), "{:?} vs {block_live:?}", block[&b.instrument]);
            assert!(same(&fund_held[&b.instrument], fund_live), "{:?} vs {fund_live:?}", fund_held[&b.instrument]);
            assert!((fund_held[&b.instrument].realized_pnl + 0.25).abs() < EPS);
            // the transfers sit at now(), after t(5)
            assert!((block_early[&b.instrument].net_qty - 4.0).abs() < EPS);
            assert!(fund_early.is_empty());
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn fill_older_than_allocation_triggers_rebuild() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let fund = new_fund(&pool).await;
            let now = Utc::now();
            fill(&pool, &b, OrderSide::Buy, "b0", 2.0, 80.0, now - Duration::seconds(10)).await;
            allocate(&pool, &b, fund, 1.0, 80.0).await;
            // traded before the allocation, after the last fill: lands before the transfer
            fill(&pool, &b, OrderSide::Buy, "b1", 1.0, 100.0, now - Duration::seconds(5)).await;
            let got = pos(&pool, b.portfolio, &b.instrument).await;
            drop_fund(&pool, &b, fund).await;
            drop_book(&pool, &b).await;
            // 2@80 + 1@100 → 3 @ 86.67; 1 out at cost → 2 @ 86.67
            close(got, PositionMath { net_qty: 2.0, avg_cost: 260.0 / 3.0, realized_pnl: 0.0 }, "block");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn concurrent_first_fills_on_new_position_both_apply() {
            let pool = test_pool().await;
            let mut lost = 0;
            for _ in 0..20 {
                let b = book(&pool).await;
                tokio::join!(
                    fill(&pool, &b, OrderSide::Buy, "c1", 2.0, 100.0, t(1)),
                    fill(&pool, &b, OrderSide::Sell, "c2", 1.0, 110.0, t(2)),
                );
                let got = pos(&pool, b.portfolio, &b.instrument).await;
                drop_book(&pool, &b).await;
                if (got.0 - 1.0).abs() > EPS || (got.2 - 10.0).abs() > EPS {
                    lost += 1;
                }
            }
            assert_eq!(lost, 0, "a concurrent first fill was lost or misordered");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn oms_fill_stores_its_trade_time() {
            use crate::domain::orders::commands::ExecutionReport;
            let pool = test_pool().await;
            let (order_id, portfolio_id, instrument_id) = seeded_order(&pool, 0).await;
            let report = ExecutionReport::Fill {
                execution_id: Uuid::new_v4().to_string(), fill_qty: 1.0, fill_price: 100.0, venue: "TEST".into(),
            };
            let applied = crate::execution::process_execution_report(&pool, order_id, report, "test", None).await;
            let row: Option<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> = sqlx::query_as(
                "SELECT e.occurred_at, p.last_trade_at FROM order_event e, position p \
                 WHERE e.order_id = $1 AND e.event_type IN ('order_partially_filled', 'order_filled') \
                   AND p.portfolio_id = $2 AND p.instrument_id = $3")
                .bind(order_id).bind(portfolio_id).bind(&instrument_id).fetch_optional(&pool).await.unwrap();
            remove_seeded(&pool, order_id).await;
            applied.unwrap();
            let (occurred, last) = row.expect("fill event and position");
            assert!(occurred.is_some(), "the fill's trade time is stored as occurred_at");
            assert_eq!(occurred, last, "the compared key is the stored key");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn late_fill_triggers_rebuild_in_trade_time_order() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "b2", 1.0, 100.0, t(2)).await;
            fill(&pool, &b, OrderSide::Sell, "s3", 1.0, 110.0, t(3)).await;
            fill(&pool, &b, OrderSide::Buy, "b1", 1.0, 90.0, t(1)).await; // late
            let got = pos(&pool, b.portfolio, &b.instrument).await;
            let last: Option<DateTime<Utc>> = sqlx::query_scalar(
                "SELECT last_trade_at FROM position WHERE portfolio_id = $1 AND instrument_id = $2")
                .bind(b.portfolio).bind(&b.instrument).fetch_one(&pool).await.unwrap();
            drop_book(&pool, &b).await;
            // buy@90, buy@100 (avg 95), sell@110 → realized 15, long 1 @ 95
            close(got, PositionMath { net_qty: 1.0, avg_cost: 95.0, realized_pnl: 15.0 }, "late fill");
            assert_eq!(last, Some(t(3)));
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn rebuild_reapplies_fees_once() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "b0", 1.0, 80.0, t(0)).await;
            fill(&pool, &b, OrderSide::Buy, "b2", 2.0, 100.0, t(2)).await;
            fee(&pool, &b, OrderSide::Buy, "b2", 0.1, FeeEffect::Base).await;
            fee(&pool, &b, OrderSide::Buy, "b2", 0.5, FeeEffect::Quote).await;
            fill(&pool, &b, OrderSide::Sell, "s1", 1.0, 120.0, t(1)).await; // late
            let got = pos(&pool, b.portfolio, &b.instrument).await;
            drop_book(&pool, &b).await;
            // long 1@80, sell@120 → +40 flat, buy 2@100; base fee → 1.9; quote fee → 39.5
            close(got, PositionMath { net_qty: 1.9, avg_cost: 100.0, realized_pnl: 39.5 }, "fees once");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn rebuild_includes_transfers() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let fund = Uuid::new_v4();
            sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
                .bind(fund).bind(format!("ZZFUND{}", &fund.simple().to_string()[..8])).execute(&pool).await.unwrap();
            fill(&pool, &b, OrderSide::Buy, "b0", 1.0, 80.0, t(0)).await;
            fill(&pool, &b, OrderSide::Buy, "b2", 2.0, 100.0, t(2)).await;
            let mut tx = pool.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO allocation (order_id, from_portfolio_id, to_portfolio_id, instrument_id, qty, price) \
                 VALUES ($1, $2, $3, $4, 1, 100)")
                .bind(b.buy).bind(b.portfolio).bind(fund).bind(&b.instrument).execute(&mut *tx).await.unwrap();
            persist_transfer(&mut tx, b.portfolio, fund, &b.instrument, OrderSide::Buy, 1.0, 100.0).await.unwrap();
            tx.commit().await.unwrap();
            fill(&pool, &b, OrderSide::Sell, "s1", 1.0, 120.0, t(1)).await; // late, before the block fill
            let got = pos(&pool, b.portfolio, &b.instrument).await;
            let fund_pos = pos(&pool, fund, &b.instrument).await;
            sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(b.buy).execute(&pool).await.unwrap();
            sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(fund).execute(&pool).await.unwrap();
            sqlx::query("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1").bind(fund).execute(&pool).await.unwrap();
            sqlx::query("DELETE FROM portfolio WHERE id = $1").bind(fund).execute(&pool).await.unwrap();
            drop_book(&pool, &b).await;
            // long 1@80, sell@120 → +40 flat, buy 2@100; 1 transferred out at cost → long 1@100
            close(got, PositionMath { net_qty: 1.0, avg_cost: 100.0, realized_pnl: 40.0 }, "block");
            close(fund_pos, PositionMath { net_qty: 1.0, avg_cost: 100.0, realized_pnl: 0.0 }, "fund");
        }

        /// The fee of a fill moves with its quantity. A rebuild of both sides keeps the numbers.
        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn fee_transfer_moves_realized_pnl_and_rebuild_keeps_it() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let fund = new_fund(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "b0", 4.0, 100.0, t(1)).await;
            fee(&pool, &b, OrderSide::Buy, "b0", 2.0, FeeEffect::Quote).await;
            allocate(&pool, &b, fund, 4.0, 100.0).await;
            let fee_id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO order_fee (order_id, fee_id, execution_id, portfolio_id, instrument_id, amount, currency, effect) \
                 VALUES ($1, $2, 'b0', $3, $4, 2, 'X', 'quote')")
                .bind(b.buy).bind(&fee_id).bind(b.portfolio).bind(&b.instrument).execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO allocation_fee (order_id, fee_id, to_portfolio_id, from_portfolio_id, instrument_id, amount, currency) \
                 VALUES ($1, $2, $3, $4, $5, 2, 'X')")
                .bind(b.buy).bind(&fee_id).bind(fund).bind(b.portfolio).bind(&b.instrument).execute(&pool).await.unwrap();
            let mut tx = pool.begin().await.unwrap();
            persist_fee_transfer(&mut tx, b.portfolio, fund, &b.instrument, 2.0).await.unwrap();
            tx.commit().await.unwrap();
            let live = (pos(&pool, b.portfolio, &b.instrument).await, pos(&pool, fund, &b.instrument).await);
            let mut tx = pool.begin().await.unwrap();
            rebuild_position(&mut tx, b.portfolio, &b.instrument).await.unwrap();
            rebuild_position(&mut tx, fund, &b.instrument).await.unwrap();
            tx.commit().await.unwrap();
            let rebuilt = (pos(&pool, b.portfolio, &b.instrument).await, pos(&pool, fund, &b.instrument).await);
            sqlx::query("DELETE FROM allocation_fee WHERE order_id = $1").bind(b.buy).execute(&pool).await.unwrap();
            drop_fund(&pool, &b, fund).await;
            drop_book(&pool, &b).await;
            close(live.0, PositionMath { net_qty: 0.0, avg_cost: 0.0, realized_pnl: 0.0 }, "staging live");
            close(live.1, PositionMath { net_qty: 4.0, avg_cost: 100.0, realized_pnl: -2.0 }, "fund live");
            close(rebuilt.0, PositionMath { net_qty: 0.0, avg_cost: 0.0, realized_pnl: 0.0 }, "staging rebuilt");
            close(rebuilt.1, PositionMath { net_qty: 4.0, avg_cost: 100.0, realized_pnl: -2.0 }, "fund rebuilt");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn rebuild_missing_restores_a_dropped_position() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "b0", 1.0, 80.0, t(0)).await;
            fill(&pool, &b, OrderSide::Sell, "s1", 0.5, 120.0, t(1)).await;
            let before = pos(&pool, b.portfolio, &b.instrument).await;
            // As the instrument-merge migration leaves it: fills, no position row.
            sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(b.portfolio).execute(&pool).await.unwrap();
            let rebuilt = rebuild_missing_scoped(&pool, Some(b.portfolio)).await;
            let after = pos(&pool, b.portfolio, &b.instrument).await;
            // Idempotent: the row exists now, so a second pass leaves it alone.
            let again = rebuild_missing_scoped(&pool, Some(b.portfolio)).await;
            let after_again = pos(&pool, b.portfolio, &b.instrument).await;
            drop_book(&pool, &b).await;
            assert!(rebuilt.unwrap() >= 1);
            again.unwrap();
            assert_eq!(after, before);
            assert_eq!(after_again, before);
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn equal_trade_times_order_by_execution_id() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "a0", 1.0, 90.0, t(1)).await;
            // same trade time: "x-b" arrives first, "x-a" sorts first
            fill(&pool, &b, OrderSide::Buy, "x-b", 1.0, 100.0, t(2)).await;
            fill(&pool, &b, OrderSide::Sell, "x-a", 1.0, 110.0, t(2)).await;
            let got = pos(&pool, b.portfolio, &b.instrument).await;
            drop_book(&pool, &b).await;
            // long 1@90; x-a sells it → +20, flat; x-b buys → long 1@100
            close(got, PositionMath { net_qty: 1.0, avg_cost: 100.0, realized_pnl: 20.0 }, "equal times");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn full_rebuild_matches_late_fill_rebuild() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "b0", 1.0, 80.0, t(0)).await;
            fill(&pool, &b, OrderSide::Buy, "b2", 2.0, 100.0, t(2)).await;
            fee(&pool, &b, OrderSide::Buy, "b2", 0.1, FeeEffect::Base).await;
            fill(&pool, &b, OrderSide::Sell, "s1", 1.0, 120.0, t(1)).await; // late
            let live = pos(&pool, b.portfolio, &b.instrument).await;
            let rebuilt = rebuild_positions_scoped(&pool, Some(b.portfolio)).await;
            let after = pos(&pool, b.portfolio, &b.instrument).await;
            drop_book(&pool, &b).await;
            rebuilt.unwrap();
            close(live, PositionMath { net_qty: 1.9, avg_cost: 100.0, realized_pnl: 40.0 }, "live");
            assert_eq!(after, live);
        }

        /// A rebuild waits for a writer holding the position lock, then sees its
        /// fill: it neither overwrites an in-flight booking nor misses it.
        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn rebuild_waits_for_in_flight_fill() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            fill(&pool, &b, OrderSide::Buy, "w0", 1.0, 100.0, t(0)).await;
            // a writer mid-booking: lock held, fill appended and applied, not committed
            let mut tx = pool.begin().await.unwrap();
            let payload = OrderEventPayload::OrderPartiallyFilled {
                execution_id: "w1".into(), fill_qty: 1.0, fill_price: 200.0, cum_qty: 1.0, leaves_qty: 0.0, avg_px: 200.0, venue: "TEST".into(),
            };
            append(&pool, &mut tx, b.buy, OrderEventType::OrderPartiallyFilled, payload, Some(t(1))).await;
            persist_fill(&mut tx, b.portfolio, &b.instrument, OrderSide::Buy, 1.0, 200.0, t(1), "w1").await.unwrap();
            let rebuild = tokio::spawn({
                let pool = pool.clone();
                let portfolio = b.portfolio;
                async move { rebuild_positions_scoped(&pool, Some(portfolio)).await }
            });
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let waited = !rebuild.is_finished();
            tx.commit().await.unwrap();
            let rebuilt = rebuild.await.unwrap();
            let after = pos(&pool, b.portfolio, &b.instrument).await;
            drop_book(&pool, &b).await;
            rebuilt.unwrap();
            assert!(waited, "rebuild did not wait for the position lock");
            close(after, PositionMath { net_qty: 2.0, avg_cost: 150.0, realized_pnl: 0.0 }, "after");
        }

        /// A reported strategy (own portfolio) on the book's instrument, with one batch.
        pub(crate) struct Reported { pub(crate) code: String, pub(crate) portfolio: Uuid, pub(crate) owner: Uuid }

        pub(crate) async fn reported(pool: &PgPool) -> Reported {
            let portfolio = new_fund(pool).await;
            let owner = Uuid::new_v4();
            let code = format!("ZZRPT{}", owner.simple());
            sqlx::query("INSERT INTO principal (id, code, principal_type, status) VALUES ($1, $2, 'HUMAN', 'ACTIVE')")
                .bind(owner).bind(&code).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO strategy (code, name, portfolio_id, owner_principal_id, mode) VALUES ($1, $1, $2, $3, 'REPORTED')")
                .bind(&code).bind(portfolio).bind(owner).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO reported_batch (strategy_code, batch_id, response_json, payload_json) VALUES ($1, 'b', '{}', '{}')")
                .bind(&code).execute(pool).await.unwrap();
            Reported { code, portfolio, owner }
        }

        pub(crate) async fn drop_reported(pool: &PgPool, r: &Reported) {
            for (sql, bind) in [
                ("DELETE FROM strategy WHERE code = $1", r.code.clone()),
                ("DELETE FROM principal WHERE id = $1::uuid", r.owner.to_string()),
                ("DELETE FROM position WHERE portfolio_id = $1::uuid", r.portfolio.to_string()),
                ("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1::uuid", r.portfolio.to_string()),
                ("DELETE FROM portfolio WHERE id = $1::uuid", r.portfolio.to_string()),
            ] {
                sqlx::query(sql).bind(bind).execute(pool).await.expect(sql);
            }
        }

        /// Insert one reported fill row (no position effect by itself).
        #[allow(clippy::too_many_arguments)]
        pub(crate) async fn report(
            conn: &mut PgConnection, r: &Reported, instrument: &str, exec: &str, side: &str,
            qty: f64, price: f64, at: DateTime<Utc>, fee: Option<(f64, &str)>,
        ) {
            sqlx::query(
                "INSERT INTO reported_fill (id, strategy_code, batch_id, venue, account_ref, exec_id, symbol, \
                   instrument_id, side, qty, price, fee, fee_asset, fee_effect, trade_time, raw_json) \
                 VALUES ($1, $2, 'b', 'TEST', 'acct', $3, 'SYM', $4::bigint, $5, $6, $7, $8, 'X', $9, $10, '{}')")
                .bind(Uuid::new_v4()).bind(&r.code).bind(exec).bind(instrument).bind(side)
                .bind(qty).bind(price).bind(fee.map(|f| f.0)).bind(fee.map(|f| f.1)).bind(at)
                .execute(conn).await.expect("insert reported fill");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn rebuild_keeps_reported_fills() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let r = reported(&pool).await;
            let mut conn = pool.acquire().await.unwrap();
            report(&mut conn, &r, &b.instrument, "r1", "BUY", 1.0, 100.0, t(1), None).await;
            report(&mut conn, &r, &b.instrument, "r2", "SELL", 1.0, 110.0, t(2), None).await;
            drop(conn);
            let res = rebuild_positions_scoped(&pool, Some(r.portfolio)).await;
            let got = pos(&pool, r.portfolio, &b.instrument).await;
            drop_reported(&pool, &r).await;
            drop_book(&pool, &b).await;
            res.unwrap();
            close(got, PositionMath { net_qty: 0.0, avg_cost: 0.0, realized_pnl: 10.0 }, "reported rebuild");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn late_reported_fill_rebuilds_in_trade_time_order() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let r = reported(&pool).await;
            for (exec, side, os, price, at) in [("r2", "BUY", OrderSide::Buy, 100.0, t(2)), ("r3", "SELL", OrderSide::Sell, 110.0, t(3)), ("r1", "BUY", OrderSide::Buy, 90.0, t(1))] {
                let mut tx = pool.begin().await.unwrap();
                report(&mut tx, &r, &b.instrument, exec, side, 1.0, price, at, None).await;
                persist_fill(&mut tx, r.portfolio, &b.instrument, os, 1.0, price, at, &format!("TEST|acct|{exec}")).await.unwrap();
                tx.commit().await.unwrap();
            }
            let incremental = pos(&pool, r.portfolio, &b.instrument).await;
            let res = rebuild_positions_scoped(&pool, Some(r.portfolio)).await;
            let rebuilt = pos(&pool, r.portfolio, &b.instrument).await;
            drop_reported(&pool, &r).await;
            drop_book(&pool, &b).await;
            res.unwrap();
            let want = PositionMath { net_qty: 1.0, avg_cost: 95.0, realized_pnl: 15.0 };
            close(incremental, want, "late reported fill");
            close(rebuilt, want, "rebuild after late reported fill");
        }

        #[tokio::test]
        #[ignore = "needs a live Postgres; run with --ignored"]
        async fn reported_quote_fee_reduces_realized() {
            let pool = test_pool().await;
            let b = book(&pool).await;
            let r = reported(&pool).await;
            let mut tx = pool.begin().await.unwrap();
            report(&mut tx, &r, &b.instrument, "r1", "BUY", 1.0, 100.0, t(1), Some((0.5, "Quote"))).await;
            persist_fill(&mut tx, r.portfolio, &b.instrument, OrderSide::Buy, 1.0, 100.0, t(1), "TEST|acct|r1").await.unwrap();
            persist_reported_fee(&mut tx, r.portfolio, &b.instrument, "TEST|acct|r1", t(1), 0.5, FeeEffect::Quote).await.unwrap();
            report(&mut tx, &r, &b.instrument, "r2", "SELL", 1.0, 110.0, t(2), Some((0.001, "Other"))).await;
            persist_fill(&mut tx, r.portfolio, &b.instrument, OrderSide::Sell, 1.0, 110.0, t(2), "TEST|acct|r2").await.unwrap();
            tx.commit().await.unwrap();
            let incremental = pos(&pool, r.portfolio, &b.instrument).await;
            let res = rebuild_positions_scoped(&pool, Some(r.portfolio)).await;
            let rebuilt = pos(&pool, r.portfolio, &b.instrument).await;
            drop_reported(&pool, &r).await;
            drop_book(&pool, &b).await;
            res.unwrap();
            let want = PositionMath { net_qty: 0.0, avg_cost: 0.0, realized_pnl: 9.5 };
            close(incremental, want, "incremental quote fee");
            close(rebuilt, want, "rebuilt quote fee");
        }
    }
}
