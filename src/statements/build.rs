//! Builds a statement from the position replay list, the order log and `daily_close`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::positions::{self, Held, InstrumentClass};

/// A stored close is used when it is at most this many days older than the day.
const CLOSE_MAX_AGE_DAYS: i64 = 7;
/// The most trade rows (or fee rows) one day may have. More gives an error, not a cut list.
pub const MAX_ROWS: usize = 50_000;
/// The message of the error for a day over [`MAX_ROWS`].
pub const TOO_MANY_ROWS: &str = "too many rows in one day";

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Statement {
    pub portfolio_id: Uuid,
    pub portfolio_code: String,
    pub date: NaiveDate,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub generated_at: DateTime<Utc>,
    pub summary: Vec<CurrencySummary>,
    pub positions: Vec<Line>,
    pub trades: Vec<Trade>,
    pub fees: Vec<Fee>,
}

/// One instrument. Money uses the instrument currency, with no FX.
/// A value with no stored close is `None` and `no_price_reason` says why. It is never 0.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Line {
    pub instrument_id: String,
    pub symbol: String,
    pub currency: String,
    pub open_qty: f64,
    pub open_avg_cost: f64,
    pub close_qty: f64,
    pub close_avg_cost: f64,
    pub realized_pnl_day: f64,
    /// The close used for the opening position.
    pub open_close_px: Option<f64>,
    pub open_close_date: Option<NaiveDate>,
    pub open_close_kind: Option<String>,
    /// The close used for the closing position.
    pub close_px: Option<f64>,
    pub close_date: Option<NaiveDate>,
    /// `settlement`, `official_close` or `utc_close`.
    pub close_kind: Option<String>,
    pub unrealized_open: Option<f64>,
    pub unrealized_close: Option<f64>,
    /// (realized + unrealized at the end) minus (realized + unrealized at the start).
    pub total_pnl: Option<f64>,
    pub no_price_reason: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Trade {
    pub at: DateTime<Utc>,
    pub order_id: Option<Uuid>,
    pub instrument_id: String,
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub execution_id: Option<String>,
    pub venue: Option<String>,
    /// `fill`, `allocation_in`, `allocation_out` or `reported`.
    pub source: String,
    pub currency: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Fee {
    pub at: DateTime<Utc>,
    /// `None` for a reported fill.
    pub order_id: Option<Uuid>,
    pub instrument_id: String,
    pub symbol: String,
    pub amount: f64,
    /// The currency of the fee. It can differ from the instrument currency.
    pub currency: String,
    /// `quote`, `base` or `other`.
    pub effect: String,
    pub fee_id: String,
    /// `order`, `allocation_in`, `allocation_out` or `reported`.
    /// An allocation fee share moves a quote fee between two portfolios: `in` is +, `out` is -.
    pub source: String,
    /// False for an `other` fee: it is shown but it does not change quantity or realized P&L.
    pub moves_pnl: bool,
}

/// One instrument currency. Nothing is added across currencies.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CurrencySummary {
    pub currency: String,
    pub realized_pnl_day: f64,
    /// `None` while any line of this currency has no close.
    pub total_pnl: Option<f64>,
    pub unpriced_lines: i64,
    /// Fees of this currency's instruments, summed per fee currency.
    pub fees: Vec<(String, f64)>,
}

/// UTC midnights around `date`: the day is `[from, to)`.
pub fn day_bounds(date: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
    let from = date.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
    (from, from + Duration::days(1))
}

/// Total P&L of one line over the day. `None` when an end holds a position and has no close.
/// A flat end has no unrealized part, so it needs no close.
pub fn total_pnl(
    open: &Held,
    close: &Held,
    class: InstrumentClass,
    contract_size: f64,
    open_px: Option<f64>,
    close_px: Option<f64>,
) -> Option<f64> {
    let end = |h: &Held, px: Option<f64>| Some(h.realized_pnl + unrealized(h, class, contract_size, px)?);
    Some(end(close, close_px)? - end(open, open_px)?)
}

/// Unrealized P&L at one end: 0 when flat, `None` when held without a close.
fn unrealized(h: &Held, class: InstrumentClass, contract_size: f64, px: Option<f64>) -> Option<f64> {
    if h.net_qty == 0.0 {
        return Some(0.0);
    }
    px.map(|p| positions::value(class, h.net_qty, h.avg_cost, contract_size, p).unrealized_pnl)
}

pub(super) struct Info {
    pub(super) symbol: String,
    pub(super) currency: String,
    class: InstrumentClass,
    contract_size: f64,
}

struct Close {
    px: f64,
    date: NaiveDate,
    kind: String,
}

const FLAT: Held = Held { net_qty: 0.0, avg_cost: 0.0, realized_pnl: 0.0 };

/// The statement of `date` (a finished day; the caller checks that). `None` for an unknown portfolio.
pub async fn build(
    pool: &PgPool,
    portfolio_id: Uuid,
    date: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Option<Statement>, sqlx::Error> {
    let (from, to) = day_bounds(date);
    // One snapshot for every read below, so a booking in between cannot split the statement.
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY").execute(&mut *tx).await?;
    let Some(portfolio_code) = sqlx::query_scalar::<_, String>("SELECT code FROM portfolio WHERE id = $1")
        .bind(portfolio_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(None);
    };
    let mut prefixes = positions::as_of_many(&mut tx, portfolio_id, &[from, to]).await?;
    let close = prefixes.pop().expect("two prefixes");
    let open = prefixes.pop().expect("two prefixes");

    let mut trades = load_trades(&mut tx, portfolio_id, from, to, MAX_ROWS).await?;
    let mut fees = load_fees(&mut tx, portfolio_id, from, to, MAX_ROWS).await?;

    // Every instrument held at either end, traded that day, or with a realized change.
    let realized = |m: &HashMap<String, Held>, id: &str| m.get(id).unwrap_or(&FLAT).realized_pnl;
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for (id, h) in open.iter().chain(close.iter()) {
        if h.net_qty != 0.0 || realized(&open, id) != realized(&close, id) {
            ids.insert(id.clone());
        }
    }
    ids.extend(trades.iter().map(|t| t.instrument_id.clone()));
    ids.extend(fees.iter().map(|f| f.instrument_id.clone()));

    let numeric: Vec<i64> = ids.iter().filter_map(|i| i.parse().ok()).collect();
    let info = load_info(&mut tx, &numeric).await?;
    let close_prices = load_closes(&mut tx, &numeric, date).await?;
    let open_prices = load_closes(&mut tx, &numeric, date - Duration::days(1)).await?;
    let info_of = |id: &str| -> Info {
        match id.parse::<i64>().ok().and_then(|n| info.get(&n)) {
            Some(i) => Info { symbol: i.symbol.clone(), currency: i.currency.clone(), class: i.class, contract_size: i.contract_size },
            None => Info { symbol: id.to_string(), currency: "XXX".into(), class: InstrumentClass::Other, contract_size: 1.0 },
        }
    };

    let mut summary: BTreeMap<String, CurrencySummary> = BTreeMap::new();

    let mut lines = Vec::new();
    for id in &ids {
        let inf = info_of(id);
        let (o, c) = (open.get(id).unwrap_or(&FLAT), close.get(id).unwrap_or(&FLAT));
        let (op, cp) = (close_of(&open_prices, id), close_of(&close_prices, id));
        let total = total_pnl(o, c, inf.class, inf.contract_size, op.map(|p| p.px), cp.map(|p| p.px));
        let mut missing = Vec::new();
        if o.net_qty != 0.0 && op.is_none() {
            missing.push(format!(
                "no stored close within {CLOSE_MAX_AGE_DAYS} days up to {} for the opening position",
                date - Duration::days(1)
            ));
        }
        if c.net_qty != 0.0 && cp.is_none() {
            missing.push(format!("no stored close within {CLOSE_MAX_AGE_DAYS} days up to {date} for the closing position"));
        }
        let day_realized = c.realized_pnl - o.realized_pnl;
        let s = summary_slot_mut(&mut summary, &inf.currency);
        s.realized_pnl_day += day_realized;
        match total {
            Some(t) => s.total_pnl = s.total_pnl.map(|x| x + t),
            None => {
                s.total_pnl = None;
                s.unpriced_lines += 1;
            }
        }
        lines.push(Line {
            instrument_id: id.clone(),
            symbol: inf.symbol,
            currency: inf.currency,
            open_qty: o.net_qty,
            open_avg_cost: o.avg_cost,
            close_qty: c.net_qty,
            close_avg_cost: c.avg_cost,
            realized_pnl_day: day_realized,
            open_close_px: op.map(|p| p.px),
            open_close_date: op.map(|p| p.date),
            open_close_kind: op.map(|p| p.kind.clone()),
            close_px: cp.map(|p| p.px),
            close_date: cp.map(|p| p.date),
            close_kind: cp.map(|p| p.kind.clone()),
            unrealized_open: unrealized(o, inf.class, inf.contract_size, op.map(|p| p.px)),
            unrealized_close: unrealized(c, inf.class, inf.contract_size, cp.map(|p| p.px)),
            total_pnl: total,
            no_price_reason: (!missing.is_empty()).then(|| missing.join("; ")),
        });
    }

    for t in &mut trades {
        let inf = info_of(&t.instrument_id);
        t.symbol = inf.symbol;
        t.currency = inf.currency;
    }
    for f in &mut fees {
        let inf = info_of(&f.instrument_id);
        f.symbol = inf.symbol;
        let s = summary_slot_mut(&mut summary, &inf.currency);
        match s.fees.iter_mut().find(|(c, _)| *c == f.currency) {
            Some((_, sum)) => *sum += f.amount,
            None => s.fees.push((f.currency.clone(), f.amount)),
        }
    }
    for s in summary.values_mut() {
        s.fees.sort_by(|a, b| a.0.cmp(&b.0));
    }

    tx.commit().await?;
    Ok(Some(Statement {
        portfolio_id,
        portfolio_code,
        date,
        from,
        to,
        generated_at: now,
        summary: summary.into_values().collect(),
        positions: lines,
        trades,
        fees,
    }))
}

/// The stored close of an instrument id, if it has one.
fn close_of<'a>(m: &'a HashMap<i64, Close>, id: &str) -> Option<&'a Close> {
    m.get(&id.parse::<i64>().ok()?)
}

/// The summary of one currency, created empty on first use.
fn summary_slot_mut<'a>(m: &'a mut BTreeMap<String, CurrencySummary>, ccy: &str) -> &'a mut CurrencySummary {
    m.entry(ccy.to_string()).or_insert_with(|| CurrencySummary {
        currency: ccy.to_string(),
        realized_pnl_day: 0.0,
        total_pnl: Some(0.0),
        unpriced_lines: 0,
        fees: Vec::new(),
    })
}

/// Fills, allocation transfers and reported fills of the portfolio in `[from, to)`.
pub(super) async fn load_trades(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    max: usize,
) -> Result<Vec<Trade>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT * FROM ( \
           SELECT COALESCE(e.occurred_at, e.created_at) AS at, e.order_id, os.instrument_id, os.side, \
                  (e.payload_json->'payload'->>'fill_qty')::float8 AS qty, \
                  (e.payload_json->'payload'->>'fill_price')::float8 AS price, \
                  e.payload_json->'payload'->>'execution_id' AS execution_id, \
                  e.payload_json->'payload'->>'venue' AS venue, 'fill' AS source \
           FROM order_event e JOIN order_state os ON os.order_id = e.order_id \
           WHERE os.portfolio_id = $1 AND e.event_type IN ('order_partially_filled', 'order_filled') \
             AND COALESCE(e.occurred_at, e.created_at) >= $2 AND COALESCE(e.occurred_at, e.created_at) < $3 \
           UNION ALL \
           SELECT a.created_at, a.order_id, a.instrument_id, \
                  CASE os.side WHEN 'buy' THEN 'sell' ELSE 'buy' END, \
                  a.qty::float8, a.price::float8, NULL, NULL, 'allocation_out' \
           FROM allocation a JOIN order_state os ON os.order_id = a.order_id \
           WHERE a.from_portfolio_id = $1 AND a.created_at >= $2 AND a.created_at < $3 \
           UNION ALL \
           SELECT a.created_at, a.order_id, a.instrument_id, os.side, \
                  a.qty::float8, a.price::float8, NULL, NULL, 'allocation_in' \
           FROM allocation a JOIN order_state os ON os.order_id = a.order_id \
           WHERE a.to_portfolio_id = $1 AND a.created_at >= $2 AND a.created_at < $3 \
           UNION ALL \
           SELECT rf.trade_time, NULL, rf.instrument_id::text, lower(rf.side), \
                  rf.qty::float8, rf.price::float8, rf.exec_id, rf.venue, 'reported' \
           FROM reported_fill rf JOIN strategy s ON s.code = rf.strategy_code \
           WHERE COALESCE(rf.portfolio_id, s.portfolio_id) = $1 AND rf.trade_time >= $2 AND rf.trade_time < $3 \
         ) t ORDER BY at, source, execution_id NULLS LAST LIMIT $4",
    )
    .bind(portfolio_id)
    .bind(from)
    .bind(to)
    .bind(max as i64 + 1)
    .fetch_all(&mut *conn)
    .await?;
    if rows.len() > max {
        return Err(sqlx::Error::Protocol(TOO_MANY_ROWS.into()));
    }
    Ok(rows
        .iter()
        .map(|r| Trade {
            at: r.get("at"),
            order_id: r.get("order_id"),
            instrument_id: r.get("instrument_id"),
            symbol: String::new(),
            side: r.get("side"),
            qty: r.get("qty"),
            price: r.get("price"),
            execution_id: r.get("execution_id"),
            venue: r.get("venue"),
            source: r.get("source"),
            currency: String::new(),
        })
        .collect())
}

/// The fees of the portfolio whose time is in `[from, to)`: `order_fee` rows, allocation fee shares
/// and the fees of reported fills.
/// An order fee takes the time the replay gives it: its fill's trade time, else its event time.
/// A share is timed by `created_at` and a reported fee by the trade time of its fill.
/// A share is signed like its effect on the portfolio: + for the receiver, - for the giver.
pub(super) async fn load_fees(
    conn: &mut PgConnection,
    portfolio_id: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    max: usize,
) -> Result<Vec<Fee>, sqlx::Error> {
    let fill_time = positions::fill_time_sql("o.order_id", "o.execution_id");
    let rows = sqlx::query(&format!(
        "SELECT * FROM ( \
           SELECT COALESCE({fill_time}, ev.occurred_at, ev.created_at, o.booked_at) AS at, o.order_id, \
                  o.instrument_id, o.amount::float8 AS amount, o.currency, o.effect, o.fee_id, \
                  'order' AS source \
           FROM (SELECT * FROM order_fee WHERE portfolio_id = $1 AND booked_at >= $2) o \
           LEFT JOIN LATERAL ( \
               SELECT e.occurred_at, e.created_at FROM order_event e \
               WHERE e.order_id = o.order_id AND e.event_type = 'order_fee_charged' \
                 AND e.payload_json->'payload'->>'fee_id' = o.fee_id LIMIT 1) ev ON true \
           UNION ALL \
           SELECT created_at, order_id, instrument_id, -amount::float8, currency, 'quote', fee_id, 'allocation_out' \
           FROM allocation_fee WHERE from_portfolio_id = $1 AND created_at >= $2 AND created_at < $3 \
           UNION ALL \
           SELECT created_at, order_id, instrument_id, amount::float8, currency, 'quote', fee_id, 'allocation_in' \
           FROM allocation_fee WHERE to_portfolio_id = $1 AND created_at >= $2 AND created_at < $3 \
           UNION ALL \
           SELECT rf.trade_time, NULL, rf.instrument_id::text, rf.fee::float8, COALESCE(rf.fee_asset, ''), \
                  lower(rf.fee_effect), rf.exec_id, 'reported' \
           FROM reported_fill rf JOIN strategy s ON s.code = rf.strategy_code \
           WHERE rf.fee IS NOT NULL AND rf.fee_effect IS NOT NULL \
             AND COALESCE(rf.portfolio_id, s.portfolio_id) = $1 AND rf.trade_time >= $2 AND rf.trade_time < $3 \
         ) t WHERE at >= $2 AND at < $3 ORDER BY at, source, fee_id LIMIT $4"
    ))
    .bind(portfolio_id)
    .bind(from)
    .bind(to)
    .bind(max as i64 + 1)
    .fetch_all(&mut *conn)
    .await?;
    if rows.len() > max {
        return Err(sqlx::Error::Protocol(TOO_MANY_ROWS.into()));
    }
    Ok(rows
        .iter()
        .map(|r| {
            let effect: String = r.get("effect");
            Fee {
                at: r.get("at"),
                order_id: r.get("order_id"),
                instrument_id: r.get("instrument_id"),
                symbol: String::new(),
                amount: r.get("amount"),
                currency: r.get("currency"),
                moves_pnl: effect != "other",
                effect,
                fee_id: r.get("fee_id"),
                source: r.get("source"),
            }
        })
        .collect())
}

pub(super) async fn load_info(conn: &mut PgConnection, ids: &[i64]) -> Result<HashMap<i64, Info>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, symbol, COALESCE(currency, 'XXX') AS currency, COALESCE(instrument_class, '') AS class, \
                COALESCE(contract_size, 1)::float8 AS contract_size \
         FROM instrument WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let id: i64 = r.get("id");
            let symbol: Option<String> = r.get("symbol");
            let info = Info {
                symbol: symbol.unwrap_or_else(|| id.to_string()),
                currency: r.get("currency"),
                class: InstrumentClass::from_db(&r.get::<String, _>("class")),
                contract_size: r.get("contract_size"),
            };
            (id, info)
        })
        .collect())
}

/// The latest stored close of each instrument with `session_date <= upto`, at most 7 days older.
async fn load_closes(conn: &mut PgConnection, ids: &[i64], upto: NaiveDate) -> Result<HashMap<i64, Close>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT DISTINCT ON (instrument_id) instrument_id, price::float8 AS price, session_date, kind \
         FROM daily_close WHERE instrument_id = ANY($1) AND session_date <= $2 AND session_date >= $3 \
         ORDER BY instrument_id, session_date DESC",
    )
    .bind(ids)
    .bind(upto)
    .bind(upto - Duration::days(CLOSE_MAX_AGE_DAYS))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("instrument_id"), Close { px: r.get("price"), date: r.get("session_date"), kind: r.get("kind") }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::orders::state::OrderSide::{Buy, Sell};
    use crate::fees::FeeEffect;
    use crate::handlers::tests::test_pool;
    use crate::positions::tests::db::{allocate_row_free, book, drop_book, fill, new_fund, pos, report, reported, t, Book};
    use chrono::TimeZone;

    fn held(q: f64, c: f64, r: f64) -> Held {
        Held { net_qty: q, avg_cost: c, realized_pnl: r }
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
    }

    #[test]
    fn total_pnl_is_realized_plus_unrealized_change() {
        // long 10 at 100, close 100 -> 103, one sell of 4 at 105: realized +20, 6 left at 103: +18
        let open = held(10.0, 100.0, 0.0);
        let close = held(6.0, 100.0, 20.0);
        let got = total_pnl(&open, &close, InstrumentClass::Spot, 1.0, Some(100.0), Some(103.0));
        approx(got.unwrap(), 38.0);
        // a contract size scales the unrealized part only
        let got = total_pnl(&open, &close, InstrumentClass::Future, 50.0, Some(100.0), Some(103.0));
        approx(got.unwrap(), 20.0 + 6.0 * 3.0 * 50.0);
    }

    #[test]
    fn a_flat_end_needs_no_close() {
        let flat = held(0.0, 0.0, 5.0);
        approx(total_pnl(&held(0.0, 0.0, 0.0), &flat, InstrumentClass::Spot, 1.0, None, None).unwrap(), 5.0);
        // opened that day and held at the end: only the close end needs a price
        let open = held(0.0, 0.0, 0.0);
        let close = held(2.0, 10.0, 0.0);
        approx(total_pnl(&open, &close, InstrumentClass::Spot, 1.0, None, Some(11.0)).unwrap(), 2.0);
    }

    #[test]
    fn a_held_end_without_a_close_gives_none() {
        let h = held(3.0, 10.0, 0.0);
        let flat = held(0.0, 0.0, 0.0);
        assert_eq!(total_pnl(&h, &flat, InstrumentClass::Spot, 1.0, None, None), None);
        assert_eq!(total_pnl(&flat, &h, InstrumentClass::Spot, 1.0, None, None), None);
    }

    #[test]
    fn a_short_is_signed_correct() {
        let short = held(-10.0, 100.0, 0.0);
        let flat = held(0.0, 0.0, 0.0);
        // the price falls 100 -> 97: a short gains 30
        approx(total_pnl(&flat, &short, InstrumentClass::Spot, 1.0, None, Some(97.0)).unwrap(), 30.0);
        // the price rises to 103: a short loses 30
        approx(total_pnl(&flat, &short, InstrumentClass::Spot, 1.0, None, Some(103.0)).unwrap(), -30.0);
    }

    #[test]
    fn day_bounds_are_utc_midnights() {
        let (from, to) = day_bounds(NaiveDate::from_ymd_opt(2026, 11, 2).unwrap());
        assert_eq!(from, Utc.with_ymd_and_hms(2026, 11, 2, 0, 0, 0).unwrap());
        assert_eq!(to, Utc.with_ymd_and_hms(2026, 11, 3, 0, 0, 0).unwrap());
    }

    // Database tests. The books use fixed days in November 2026: day n starts at t(86400 * (n - 1)).

    const DAY: i64 = 86_400;

    fn day(n: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, n).unwrap()
    }

    async fn statement(pool: &PgPool, portfolio: Uuid, n: u32) -> Statement {
        build(pool, portfolio, day(n), Utc::now()).await.unwrap().expect("known portfolio")
    }

    async fn close_row(pool: &PgPool, instrument: &str, date: NaiveDate, price: f64, kind: &str) {
        sqlx::query("INSERT INTO daily_close (instrument_id, session_date, price, kind, source) VALUES ($1::bigint, $2, $3, $4, 'test')")
            .bind(instrument)
            .bind(date)
            .bind(price)
            .bind(kind)
            .execute(pool)
            .await
            .unwrap();
    }

    /// One `order_fee` row on the buy order of the book. The position effect is not booked here.
    async fn fee_row(pool: &PgPool, b: &Book, exec: Option<&str>, amount: f64, currency: &str, effect: &str) {
        sqlx::query(
            "INSERT INTO order_fee (order_id, fee_id, execution_id, portfolio_id, instrument_id, amount, currency, effect) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(b.buy)
        .bind(Uuid::new_v4().to_string())
        .bind(exec)
        .bind(b.portfolio)
        .bind(&b.instrument)
        .bind(amount)
        .bind(currency)
        .bind(effect)
        .execute(pool)
        .await
        .unwrap();
    }

    fn signed(t: &Trade) -> f64 {
        let buy = (t.source == "allocation_out") != (t.side == "buy");
        if buy { t.qty } else { -t.qty }
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn closing_equals_opening_plus_the_days_inputs() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "e1", 5.0, 100.0, t(100)).await;
        fill(&pool, &b, Buy, "e2", 3.0, 102.0, t(200)).await;
        fill(&pool, &b, Buy, "e3", 2.0, 104.0, t(DAY + 10)).await;
        fill(&pool, &b, Sell, "e4", 4.0, 110.0, t(DAY + 20)).await;
        fee_row(&pool, &b, Some("e3"), 0.01, "BTC", "base").await;
        crate::positions::tests::db::fee(&pool, &b, Buy, "e3", 0.01, FeeEffect::Base).await;
        let s = statement(&pool, b.portfolio, 2).await;
        drop_book(&pool, &b).await;
        let l = &s.positions[0];
        let flow: f64 = s.trades.iter().map(signed).sum();
        let base: f64 = s.fees.iter().filter(|f| f.effect == "base").map(|f| f.amount).sum();
        assert_eq!(s.trades.len(), 2);
        approx(l.open_qty, 8.0);
        approx(l.close_qty, l.open_qty + flow - base);
        approx(l.close_qty, 5.99);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn statement_matches_positions_when_nothing_follows() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "m1", 5.0, 100.0, t(100)).await;
        fill(&pool, &b, Sell, "m2", 2.0, 110.0, t(200)).await;
        fill(&pool, &b, Sell, "m3", 6.0, 90.0, t(300)).await;
        let live = pos(&pool, b.portfolio, &b.instrument).await;
        let s = statement(&pool, b.portfolio, 1).await;
        drop_book(&pool, &b).await;
        let l = &s.positions[0];
        approx(l.close_qty, live.0);
        approx(l.close_avg_cost, live.1);
        approx(l.realized_pnl_day, live.2);
        assert_eq!(s.positions.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_late_fill_changes_the_regenerated_day() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "l1", 5.0, 100.0, t(100)).await;
        fill(&pool, &b, Sell, "l3", 5.0, 120.0, t(300)).await;
        let first = statement(&pool, b.portfolio, 1).await;
        // booked later, traded earlier than the sell
        fill(&pool, &b, Buy, "l2", 5.0, 80.0, t(200)).await;
        let second = statement(&pool, b.portfolio, 1).await;
        drop_book(&pool, &b).await;
        assert_eq!((first.trades.len(), second.trades.len()), (2, 3));
        approx(first.positions[0].realized_pnl_day, 100.0);
        approx(second.positions[0].close_qty, 5.0);
        approx(second.positions[0].realized_pnl_day, 5.0 * (120.0 - 90.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn allocation_transfers_appear_as_trades() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        let fund = new_fund(&pool).await;
        fill(&pool, &b, Buy, "a1", 4.0, 100.0, t(100)).await;
        allocate_row_free(&pool, &b, fund, 1.5, 100.0, t(500)).await;
        let block = statement(&pool, b.portfolio, 1).await;
        let to_fund = statement(&pool, fund, 1).await;
        sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(b.buy).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM portfolio WHERE id = $1").bind(fund).execute(&pool).await.unwrap();
        drop_book(&pool, &b).await;
        let out: Vec<_> = block.trades.iter().filter(|t| t.source == "allocation_out").collect();
        let inn: Vec<_> = to_fund.trades.iter().filter(|t| t.source == "allocation_in").collect();
        assert_eq!((out.len(), inn.len()), (1, 1));
        assert_eq!((out[0].at, inn[0].at), (t(500), t(500)));
        assert_eq!((out[0].side.as_str(), inn[0].side.as_str()), ("sell", "buy"));
        approx(block.positions[0].close_qty, 2.5);
        approx(to_fund.positions[0].close_qty, 1.5);
        assert_eq!(to_fund.trades.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_reported_fill_appears_as_a_reported_trade() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        let r = reported(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        report(&mut conn, &r, &b.instrument, "r1", "BUY", 2.0, 100.0, t(100), None).await;
        drop(conn);
        let s = statement(&pool, r.portfolio, 1).await;
        crate::positions::tests::db::drop_reported(&pool, &r).await;
        drop_book(&pool, &b).await;
        assert_eq!(s.trades.len(), 1);
        let tr = &s.trades[0];
        assert_eq!((tr.source.as_str(), tr.side.as_str(), tr.execution_id.as_deref(), tr.venue.as_deref()), ("reported", "buy", Some("r1"), Some("TEST")));
        assert!(tr.order_id.is_none());
        approx(s.positions[0].close_qty, 2.0);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn fees_sit_on_the_day_of_their_fill_and_keep_their_currency() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "f1", 1.0, 100.0, t(100)).await;
        fee_row(&pool, &b, Some("f1"), 0.5, "USD", "quote").await;
        fee_row(&pool, &b, Some("f1"), 0.001, "BTC", "base").await;
        fee_row(&pool, &b, Some("f1"), 0.2, "BNB", "other").await;
        // no fill to follow: it sits on its booking day, which is today
        fee_row(&pool, &b, None, 9.0, "USD", "quote").await;
        let on_fill_day = statement(&pool, b.portfolio, 1).await;
        let next_day = statement(&pool, b.portfolio, 2).await;
        drop_book(&pool, &b).await;
        let mut got: Vec<_> = on_fill_day.fees.iter().map(|f| (f.currency.as_str(), f.effect.as_str(), f.amount)).collect();
        got.sort_by(|a, b| a.0.cmp(b.0));
        assert_eq!(got, vec![("BNB", "other", 0.2), ("BTC", "base", 0.001), ("USD", "quote", 0.5)]);
        assert!(on_fill_day.fees.iter().all(|f| f.at == t(100)));
        assert!(next_day.fees.is_empty());
        let sum = &on_fill_day.summary[0].fees;
        assert_eq!(sum.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>(), vec!["BNB", "BTC", "USD"]);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn fee_lists_reconcile_with_realized_pnl() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        let fund = new_fund(&pool).await;
        let r = reported(&pool).await;
        fill(&pool, &b, Buy, "g1", 4.0, 100.0, t(100)).await;
        crate::positions::tests::db::fee(&pool, &b, Buy, "g1", 0.5, FeeEffect::Quote).await;
        let fee_id: String = sqlx::query_scalar(
            "SELECT payload_json->'payload'->>'fee_id' FROM order_event \
             WHERE order_id = $1 AND event_type = 'order_fee_charged' ORDER BY global_position DESC LIMIT 1",
        )
        .bind(b.buy)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO order_fee (order_id, fee_id, execution_id, portfolio_id, instrument_id, amount, currency, effect) \
             VALUES ($1, $2, 'g1', $3, $4, 0.5, 'USD', 'quote')",
        )
        .bind(b.buy)
        .bind(&fee_id)
        .bind(b.portfolio)
        .bind(&b.instrument)
        .execute(&pool)
        .await
        .unwrap();
        crate::positions::tests::db::allocate_row_free(&pool, &b, fund, 1.0, 100.0, t(500)).await;
        sqlx::query(
            "INSERT INTO allocation_fee (order_id, fee_id, to_portfolio_id, from_portfolio_id, instrument_id, amount, currency, created_at) \
             VALUES ($1, $2, $3, $4, $5, 0.25, 'USD', $6)",
        )
        .bind(b.buy)
        .bind(&fee_id)
        .bind(fund)
        .bind(b.portfolio)
        .bind(&b.instrument)
        .bind(t(500))
        .execute(&pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        crate::positions::tests::db::report(&mut conn, &r, &b.instrument, "rf1", "BUY", 1.0, 100.0, t(100), Some((0.1, "Quote"))).await;
        crate::positions::tests::db::report(&mut conn, &r, &b.instrument, "rf2", "BUY", 1.0, 100.0, t(200), Some((0.3, "Other"))).await;
        drop(conn);
        let block = statement(&pool, b.portfolio, 1).await;
        let child = statement(&pool, fund, 1).await;
        let rep = statement(&pool, r.portfolio, 1).await;
        sqlx::query("DELETE FROM allocation_fee WHERE order_id = $1").bind(b.buy).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(b.buy).execute(&pool).await.unwrap();
        crate::positions::tests::db::drop_reported(&pool, &r).await;
        sqlx::query("DELETE FROM portfolio WHERE id = $1").bind(fund).execute(&pool).await.unwrap();
        drop_book(&pool, &b).await;
        let moving = |s: &Statement| -> f64 { s.fees.iter().filter(|f| f.moves_pnl).map(|f| f.amount).sum() };
        // the receiver gets +0.25, the giver -0.25 on top of its own 0.5
        assert_eq!(child.fees.len(), 1);
        assert_eq!((child.fees[0].source.as_str(), child.fees[0].amount), ("allocation_in", 0.25));
        approx(child.positions[0].realized_pnl_day, -moving(&child));
        let mut sources: Vec<_> = block.fees.iter().map(|f| (f.source.as_str(), f.amount)).collect();
        sources.sort_by(|a, b| a.0.cmp(b.0));
        assert_eq!(sources, vec![("allocation_out", -0.25), ("order", 0.5)]);
        approx(block.positions[0].realized_pnl_day, -moving(&block));
        // reported: the quote fee moves P&L, the other fee is shown and flagged
        assert_eq!(rep.fees.len(), 2);
        assert!(rep.fees.iter().all(|f| f.source == "reported" && f.order_id.is_none()));
        let other = rep.fees.iter().find(|f| f.effect == "other").unwrap();
        assert!(!other.moves_pnl);
        approx(rep.positions[0].realized_pnl_day, -moving(&rep));
        // the summary counts every fee, per fee currency
        let usd: f64 = block.summary[0].fees.iter().filter(|(c, _)| c == "USD").map(|(_, a)| a).sum();
        approx(usd, 0.25);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_missing_close_gives_null_not_zero() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "n1", 5.0, 100.0, t(100)).await;
        let s = statement(&pool, b.portfolio, 2).await;
        drop_book(&pool, &b).await;
        let l = &s.positions[0];
        assert!(l.close_px.is_none() && l.unrealized_close.is_none() && l.total_pnl.is_none());
        assert!(l.unrealized_open.is_none() && l.open_close_px.is_none());
        assert!(l.no_price_reason.as_deref().unwrap().contains("no stored close"));
        assert_eq!((s.summary[0].total_pnl, s.summary[0].unpriced_lines), (None, 1));
        // the quantity and cost are still there
        approx(l.close_qty, 5.0);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_close_older_than_7_days_is_not_used() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "o1", 5.0, 100.0, t(100)).await;
        // day 10 asks for sessions from Nov 3 on, so a close of Nov 2 is 8 days old
        close_row(&pool, &b.instrument, day(2), 101.0, "official_close").await;
        let stale = statement(&pool, b.portfolio, 10).await;
        close_row(&pool, &b.instrument, day(3), 102.0, "official_close").await;
        let edge = statement(&pool, b.portfolio, 10).await;
        drop_book(&pool, &b).await;
        assert!(stale.positions[0].close_px.is_none() && stale.positions[0].total_pnl.is_none());
        assert_eq!((edge.positions[0].close_px, edge.positions[0].close_date), (Some(102.0), Some(day(3))));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn the_close_date_and_kind_are_shown() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        fill(&pool, &b, Buy, "c1", 5.0, 100.0, t(100)).await;
        close_row(&pool, &b.instrument, day(1), 101.0, "official_close").await;
        close_row(&pool, &b.instrument, day(2), 104.0, "settlement").await;
        // day 3: the close end uses Nov 3 or older (here Nov 2), the open end Nov 2 or older
        let s = statement(&pool, b.portfolio, 3).await;
        // day 2: the open end uses Nov 1, the close end Nov 2
        let s2 = statement(&pool, b.portfolio, 2).await;
        drop_book(&pool, &b).await;
        let l = &s2.positions[0];
        assert_eq!((l.open_close_px, l.open_close_date), (Some(101.0), Some(day(1))));
        assert_eq!(l.open_close_kind.as_deref(), Some("official_close"));
        assert_eq!((l.close_px, l.close_date, l.close_kind.as_deref()), (Some(104.0), Some(day(2)), Some("settlement")));
        approx(l.unrealized_open.unwrap(), 5.0);
        approx(l.unrealized_close.unwrap(), 20.0);
        approx(l.total_pnl.unwrap(), 15.0);
        approx(s2.summary[0].total_pnl.unwrap(), 15.0);
        // a later day with no new close falls back to the latest one
        assert_eq!(s.positions[0].close_date, Some(day(2)));
        approx(s.positions[0].total_pnl.unwrap(), 0.0);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_day_with_no_activity_has_only_the_held_lines() {
        let pool = test_pool().await;
        let held_book = book(&pool).await;
        let round_trip = book(&pool).await;
        fill(&pool, &held_book, Buy, "h1", 5.0, 100.0, t(100)).await;
        fill(&pool, &round_trip, Buy, "q1", 5.0, 100.0, t(100)).await;
        fill(&pool, &round_trip, Sell, "q2", 5.0, 110.0, t(200)).await;
        let held_day = statement(&pool, held_book.portfolio, 2).await;
        let flat_day = statement(&pool, round_trip.portfolio, 2).await;
        let active_day = statement(&pool, round_trip.portfolio, 1).await;
        drop_book(&pool, &held_book).await;
        drop_book(&pool, &round_trip).await;
        assert_eq!((held_day.positions.len(), held_day.trades.len()), (1, 0));
        approx(held_day.positions[0].realized_pnl_day, 0.0);
        assert!(flat_day.positions.is_empty());
        // the round trip is in the day it happened
        assert_eq!(active_day.positions.len(), 1);
        approx(active_day.positions[0].realized_pnl_day, 50.0);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn an_unknown_portfolio_is_none() {
        let pool = test_pool().await;
        assert!(build(&pool, Uuid::new_v4(), day(1), Utc::now()).await.unwrap().is_none());
    }
}
