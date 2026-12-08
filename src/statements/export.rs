//! CSV layouts of a statement, and trade and fee ranges. Every cell goes through `csv`.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::build::{self, Fee, Statement, Trade, MAX_ROWS, TOO_MANY_ROWS};
use crate::csv;

/// The longest range, in days, with both ends counted.
pub const MAX_RANGE_DAYS: i64 = 366;

/// One part of a statement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Section {
    Summary,
    Positions,
    Trades,
    Fees,
}

impl Section {
    pub fn parse(s: &str) -> Option<Section> {
        match s {
            "summary" => Some(Section::Summary),
            "positions" => Some(Section::Positions),
            "trades" => Some(Section::Trades),
            "fees" => Some(Section::Fees),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Section::Summary => "summary",
            Section::Positions => "positions",
            Section::Trades => "trades",
            Section::Fees => "fees",
        }
    }
}

fn time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn opt(x: Option<f64>) -> String {
    x.map(csv::num).unwrap_or_default()
}

fn head(cols: &[&str]) -> String {
    csv::line(&cols.iter().map(|c| c.to_string()).collect::<Vec<_>>())
}

/// One section of the statement.
pub fn statement_csv(s: &Statement, section: Section) -> String {
    match section {
        Section::Summary => summary_csv(s),
        Section::Positions => positions_csv(s),
        Section::Trades => trades_csv(&s.portfolio_code, &s.trades),
        Section::Fees => fees_csv(&s.portfolio_code, &s.fees),
    }
}

/// The number of data rows of a section.
pub fn section_rows(s: &Statement, section: Section) -> usize {
    match section {
        Section::Summary => s.summary.iter().map(|c| c.fees.len().max(1)).sum(),
        Section::Positions => s.positions.len(),
        Section::Trades => s.trades.len(),
        Section::Fees => s.fees.len(),
    }
}

/// One row per fee currency. A currency with no fees has one row with empty fee cells.
fn summary_csv(s: &Statement) -> String {
    let mut out = head(&["currency", "realized_pnl_day", "total_pnl", "unpriced_lines", "fee_currency", "fee"]);
    for c in &s.summary {
        let first = [csv::text(&c.currency), csv::num(c.realized_pnl_day), opt(c.total_pnl), c.unpriced_lines.to_string()];
        if c.fees.is_empty() {
            out += &csv::line(&[first.as_slice(), &[String::new(), String::new()]].concat());
        }
        for (fee_ccy, fee) in &c.fees {
            out += &csv::line(&[first.as_slice(), &[csv::text(fee_ccy), csv::num(*fee)]].concat());
        }
    }
    out
}

/// A missing close gives an empty cell, never 0.
fn positions_csv(s: &Statement) -> String {
    let mut out = head(&[
        "instrument", "symbol", "currency", "open_qty", "open_avg_cost", "close_qty", "close_avg_cost", "realized_pnl_day",
        "close_px", "close_date", "close_kind", "unrealized_close", "total_pnl", "note",
    ]);
    for l in &s.positions {
        out += &csv::line(&[
            csv::text(&l.instrument_id),
            csv::text(&l.symbol),
            csv::text(&l.currency),
            csv::num(l.open_qty),
            csv::num(l.open_avg_cost),
            csv::num(l.close_qty),
            csv::num(l.close_avg_cost),
            csv::num(l.realized_pnl_day),
            opt(l.close_px),
            l.close_date.map(|d| d.to_string()).unwrap_or_default(),
            csv::text(l.close_kind.as_deref().unwrap_or("")),
            opt(l.unrealized_close),
            opt(l.total_pnl),
            csv::text(l.no_price_reason.as_deref().unwrap_or("")),
        ]);
    }
    out
}

/// Trades, then one `TOTAL` row per currency: the number of rows in `quantity` and the sum of
/// `qty * price` in `price`. Sums use integer units.
pub fn trades_csv(portfolio: &str, rows: &[Trade]) -> String {
    let mut out = head(&[
        "time_utc", "portfolio", "order_id", "instrument", "symbol", "side", "quantity", "price", "currency", "execution_id",
        "venue", "source",
    ]);
    let mut totals: BTreeMap<&str, (usize, Vec<f64>)> = BTreeMap::new();
    for t in rows {
        out += &csv::line(&[
            time(t.at),
            csv::text(portfolio),
            t.order_id.map(|o| o.to_string()).unwrap_or_default(),
            csv::text(&t.instrument_id),
            csv::text(&t.symbol),
            csv::text(&t.side),
            csv::num(t.qty),
            csv::num(t.price),
            csv::text(&t.currency),
            csv::text(t.execution_id.as_deref().unwrap_or("")),
            csv::text(t.venue.as_deref().unwrap_or("")),
            csv::text(&t.source),
        ]);
        let e = totals.entry(&t.currency).or_default();
        e.0 += 1;
        e.1.push(t.qty * t.price);
    }
    for (ccy, (n, notionals)) in totals {
        out += &csv::line(&[
            "TOTAL".into(),
            csv::text(portfolio),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            n.to_string(),
            csv::num(csv::units_total(notionals)),
            csv::text(ccy),
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    out
}

/// Fees, then one `TOTAL` row per currency. Sums use integer units.
pub fn fees_csv(portfolio: &str, rows: &[Fee]) -> String {
    let mut out = head(&["time_utc", "portfolio", "order_id", "instrument", "symbol", "fee_id", "amount", "currency", "effect"]);
    let mut totals: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for f in rows {
        out += &csv::line(&[
            time(f.at),
            csv::text(portfolio),
            f.order_id.map(|o| o.to_string()).unwrap_or_default(),
            csv::text(&f.instrument_id),
            csv::text(&f.symbol),
            csv::text(&f.fee_id),
            csv::num(f.amount),
            csv::text(&f.currency),
            csv::text(&f.effect),
        ]);
        totals.entry(&f.currency).or_default().push(f.amount);
    }
    for (ccy, amounts) in totals {
        out += &csv::line(&[
            "TOTAL".into(),
            csv::text(portfolio),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            csv::num(csv::units_total(amounts)),
            csv::text(ccy),
            String::new(),
        ]);
    }
    out
}

/// Trades and fees of a portfolio over a range of UTC days.
#[derive(Debug)]
pub struct Range {
    pub portfolio_code: String,
    pub trades: Vec<Trade>,
    pub fees: Vec<Fee>,
}

#[derive(Debug)]
pub enum RangeError {
    UnknownPortfolio,
    /// More rows than the cap.
    TooMany,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for RangeError {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::Protocol(m) if m == TOO_MANY_ROWS => RangeError::TooMany,
            e => RangeError::Db(e),
        }
    }
}

/// `from` to `to` (UTC dates, `to` included). The caller checks the length.
/// It uses the queries of the statement, so one day of a range equals the statement of that day.
pub async fn range(pool: &PgPool, portfolio_id: Uuid, from: NaiveDate, to: NaiveDate) -> Result<Range, RangeError> {
    range_capped(pool, portfolio_id, from, to, MAX_ROWS).await
}

pub(super) async fn range_capped(
    pool: &PgPool,
    portfolio_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
    cap: usize,
) -> Result<Range, RangeError> {
    let start = build::day_bounds(from).0;
    let end = build::day_bounds(to).1;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY").execute(&mut *tx).await?;
    let Some(portfolio_code) = sqlx::query_scalar::<_, String>("SELECT code FROM portfolio WHERE id = $1")
        .bind(portfolio_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Err(RangeError::UnknownPortfolio);
    };
    let mut trades = build::load_trades(&mut tx, portfolio_id, start, end, cap).await?;
    let mut fees = build::load_fees(&mut tx, portfolio_id, start, end, cap).await?;
    let ids: Vec<i64> = trades.iter().map(|t| &t.instrument_id).chain(fees.iter().map(|f| &f.instrument_id)).filter_map(|i| i.parse().ok()).collect();
    let info = build::load_info(&mut tx, &ids).await?;
    tx.commit().await?;
    let look = |id: &str| id.parse::<i64>().ok().and_then(|n| info.get(&n)).map(|i| (i.symbol.clone(), i.currency.clone()));
    for t in &mut trades {
        (t.symbol, t.currency) = look(&t.instrument_id).unwrap_or_else(|| (t.instrument_id.clone(), "XXX".into()));
    }
    for f in &mut fees {
        f.symbol = look(&f.instrument_id).map(|x| x.0).unwrap_or_else(|| f.instrument_id.clone());
    }
    Ok(Range { portfolio_code, trades, fees })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::orders::state::OrderSide::Buy;
    use crate::handlers::tests::test_pool;
    use crate::positions::tests::db::{book, drop_book, fill, t};
    use build::{CurrencySummary, Line};

    fn trade(at: i64, sym: &str, ccy: &str, qty: f64, price: f64) -> Trade {
        Trade {
            at: t(at),
            order_id: None,
            instrument_id: "7".into(),
            symbol: sym.into(),
            side: "buy".into(),
            qty,
            price,
            execution_id: Some("e1".into()),
            venue: None,
            source: "fill".into(),
            currency: ccy.into(),
        }
    }

    fn fee(ccy: &str, amount: f64) -> Fee {
        Fee {
            at: t(0),
            order_id: None,
            instrument_id: "7".into(),
            symbol: "BTC".into(),
            amount,
            currency: ccy.into(),
            effect: "quote".into(),
            fee_id: "f1".into(),
            source: "order".into(),
            moves_pnl: true,
        }
    }

    fn statement(summary: Vec<CurrencySummary>, positions: Vec<Line>) -> Statement {
        Statement {
            portfolio_id: Uuid::nil(),
            portfolio_code: "pf".into(),
            date: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            from: t(0),
            to: t(86_400),
            generated_at: t(0),
            summary,
            positions,
            trades: vec![],
            fees: vec![],
        }
    }

    fn line(close_px: Option<f64>) -> Line {
        Line {
            instrument_id: "7".into(),
            symbol: "BTC".into(),
            currency: "USD".into(),
            open_qty: 0.0,
            open_avg_cost: 0.0,
            close_qty: 2.0,
            close_avg_cost: 100.0,
            realized_pnl_day: 0.0,
            open_close_px: None,
            open_close_date: None,
            open_close_kind: None,
            close_px,
            close_date: close_px.map(|_| NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()),
            close_kind: close_px.map(|_| "utc_close".into()),
            unrealized_open: None,
            unrealized_close: close_px.map(|p| (p - 100.0) * 2.0),
            total_pnl: close_px.map(|p| (p - 100.0) * 2.0),
            no_price_reason: close_px.is_none().then(|| "no stored close".into()),
        }
    }

    #[test]
    fn trades_csv_totals_in_integer_units() {
        let rows: Vec<Trade> = (0..1000).map(|i| trade(i, "BTC", "USD", 1.0, 0.1)).collect();
        let out = trades_csv("pf", &rows);
        let last = out.lines().last().unwrap();
        // 1000 rows, notional exactly 100
        assert_eq!(last, "TOTAL,pf,,,,,1000,100,USD,,,");
        assert_eq!(out.lines().count(), 1 + 1000 + 1);
        let fees: Vec<Fee> = (0..1000).map(|_| fee("USD", 0.1)).collect();
        assert_eq!(fees_csv("pf", &fees).lines().last().unwrap(), "TOTAL,pf,,,,,100,USD,");
    }

    #[test]
    fn totals_are_per_currency() {
        let rows = vec![trade(0, "A", "EUR", 2.0, 3.0), trade(1, "B", "USD", 1.0, 5.0)];
        let out = trades_csv("pf", &rows);
        assert!(out.contains("\nTOTAL,pf,,,,,1,6,EUR,,,\nTOTAL,pf,,,,,1,5,USD,,,\n"));
    }

    #[test]
    fn csv_cells_are_guarded() {
        let mut t1 = trade(0, "=cmd|' /C calc'!A0", "USD", 1.0, 1.0);
        t1.venue = Some("Acme, \"Inc\"".into());
        let out = trades_csv("=pf", &[t1]);
        let row = out.lines().nth(1).unwrap();
        assert!(row.contains(",'=cmd|' /C calc'!A0,"), "{row}");
        assert!(row.contains(",\"Acme, \"\"Inc\"\"\","), "{row}");
        assert!(row.contains(",'=pf,"), "{row}");
        let mut f = fee("USD", 1.0);
        f.symbol = "@x".into();
        assert!(fees_csv("pf", &[f]).contains(",'@x,"));
    }

    #[test]
    fn empty_ranges_still_have_a_header() {
        assert_eq!(
            trades_csv("pf", &[]),
            "time_utc,portfolio,order_id,instrument,symbol,side,quantity,price,currency,execution_id,venue,source\n"
        );
        assert_eq!(fees_csv("pf", &[]), "time_utc,portfolio,order_id,instrument,symbol,fee_id,amount,currency,effect\n");
        let s = statement(vec![], vec![]);
        for sec in [Section::Summary, Section::Positions, Section::Trades, Section::Fees] {
            let out = statement_csv(&s, sec);
            assert_eq!(out.lines().count(), 1, "{sec:?}");
            assert_eq!(section_rows(&s, sec), 0);
        }
    }

    #[test]
    fn summary_csv_has_a_row_per_fee_currency() {
        let usd = CurrencySummary {
            currency: "USD".into(),
            realized_pnl_day: 5.0,
            total_pnl: None,
            unpriced_lines: 1,
            fees: vec![("BNB".into(), 0.2), ("USD".into(), 0.5)],
        };
        let eur = CurrencySummary { currency: "EUR".into(), realized_pnl_day: 0.0, total_pnl: Some(1.0), unpriced_lines: 0, fees: vec![] };
        let s = statement(vec![usd, eur], vec![]);
        assert_eq!(
            statement_csv(&s, Section::Summary),
            "currency,realized_pnl_day,total_pnl,unpriced_lines,fee_currency,fee\nUSD,5,,1,BNB,0.2\nUSD,5,,1,USD,0.5\nEUR,0,1,0,,\n"
        );
        assert_eq!(section_rows(&s, Section::Summary), 3);
    }

    #[test]
    fn positions_csv_leaves_the_price_blank_not_zero_when_there_is_no_close() {
        let s = statement(vec![], vec![line(None), line(Some(103.0))]);
        let out = statement_csv(&s, Section::Positions);
        let rows: Vec<&str> = out.lines().collect();
        assert_eq!(
            rows[0],
            "instrument,symbol,currency,open_qty,open_avg_cost,close_qty,close_avg_cost,realized_pnl_day,close_px,close_date,close_kind,unrealized_close,total_pnl,note"
        );
        assert_eq!(rows[1], "7,BTC,USD,0,0,2,100,0,,,,,,no stored close");
        assert_eq!(rows[2], "7,BTC,USD,0,0,2,100,0,103,2026-11-01,utc_close,6,6,");
    }

    #[test]
    fn times_are_utc_with_z_and_sections_parse() {
        assert!(trades_csv("pf", &[trade(0, "A", "USD", 1.0, 1.0)]).contains("\n2026-11-01T00:00:00.000Z,pf,"));
        assert_eq!(Section::parse("fees"), Some(Section::Fees));
        assert_eq!(Section::parse("all"), None);
        assert_eq!(Section::parse(Section::Positions.name()), Some(Section::Positions));
    }

    // Database tests: days of November 2026, day n starts at t(86400 * (n - 1)).

    const DAY: i64 = 86_400;

    fn day(n: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, n).unwrap()
    }

    async fn order_fee(pool: &PgPool, order: Uuid, portfolio: Uuid, instrument: &str, exec: &str, amount: f64) {
        sqlx::query(
            "INSERT INTO order_fee (order_id, fee_id, execution_id, portfolio_id, instrument_id, amount, currency, effect) \
             VALUES ($1, $2, $3, $4, $5, $6, 'USD', 'quote')",
        )
        .bind(order)
        .bind(format!("fee-{exec}"))
        .bind(exec)
        .bind(portfolio)
        .bind(instrument)
        .bind(amount)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_range_equals_the_sum_of_its_days() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        for (i, d) in [0, 1, 2].into_iter().enumerate() {
            let exec = format!("r{i}");
            fill(&pool, &b, Buy, &exec, 1.0 + i as f64, 100.0, t(DAY * d + 100)).await;
            order_fee(&pool, b.buy, b.portfolio, &b.instrument, &exec, 0.5 + i as f64).await;
        }
        let r = range(&pool, b.portfolio, day(1), day(3)).await.unwrap();
        let mut days = Vec::new();
        for n in 1..=3 {
            days.push(build::build(&pool, b.portfolio, day(n), Utc::now()).await.unwrap().unwrap());
        }
        drop_book(&pool, &b).await;
        let key_t = |t: &Trade| format!("{:?}|{:?}|{}|{}|{}|{}", t.at, t.execution_id, t.qty, t.price, t.symbol, t.currency);
        let key_f = |f: &Fee| format!("{:?}|{}|{}|{}|{}", f.at, f.fee_id, f.amount, f.currency, f.symbol);
        let from_days: Vec<String> = days.iter().flat_map(|s| s.trades.iter().map(key_t)).collect();
        assert_eq!(from_days.len(), 3);
        assert_eq!(r.trades.iter().map(key_t).collect::<Vec<_>>(), from_days);
        let fees_days: Vec<String> = days.iter().flat_map(|s| s.fees.iter().map(key_f)).collect();
        assert_eq!(fees_days.len(), 3);
        assert_eq!(r.fees.iter().map(key_f).collect::<Vec<_>>(), fees_days);
        assert_eq!(r.portfolio_code, days[0].portfolio_code);
        // `to` is included: a range of day 2 only has one trade
        let one = {
            let b2 = book(&pool).await;
            fill(&pool, &b2, Buy, "x", 1.0, 1.0, t(DAY + 5)).await;
            fill(&pool, &b2, Buy, "y", 1.0, 1.0, t(DAY * 2 + 5)).await;
            let r = range(&pool, b2.portfolio, day(2), day(2)).await.unwrap();
            drop_book(&pool, &b2).await;
            r.trades.len()
        };
        assert_eq!(one, 1);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn range_over_the_cap_is_refused() {
        let pool = test_pool().await;
        let b = book(&pool).await;
        for i in 0..3 {
            fill(&pool, &b, Buy, &format!("c{i}"), 1.0, 1.0, t(100 + i)).await;
        }
        let at_cap = range_capped(&pool, b.portfolio, day(1), day(1), 3).await;
        let over = range_capped(&pool, b.portfolio, day(1), day(1), 2).await;
        let unknown = range(&pool, Uuid::new_v4(), day(1), day(1)).await;
        drop_book(&pool, &b).await;
        assert_eq!(at_cap.unwrap().trades.len(), 3);
        assert!(matches!(over, Err(RangeError::TooMany)));
        assert!(matches!(unknown, Err(RangeError::UnknownPortfolio)));
    }
}
