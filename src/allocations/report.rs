//! The allocation report of a block order, as JSON and CSV.

use serde::Serialize;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::split::{from_units, to_units};

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct CurrencyAmount {
    pub currency: String,
    pub amount: f64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ReportLeg {
    pub portfolio_id: Uuid,
    pub portfolio_code: String,
    /// Planned weight. 0 for a manual allocation.
    pub weight: f64,
    /// Allocated quantity. 0 until the block is allocated.
    pub qty: f64,
    pub price: f64,
    pub notional: f64,
    pub fees: Vec<CurrencyAmount>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Report {
    pub order_id: Uuid,
    pub symbol: String,
    pub side: String,
    /// `fixed`, `percent`, `weight`, or `manual` (no plan).
    pub mode: String,
    /// `pending`, `done` or `failed`; `none` for a manual order with no allocation.
    pub status: String,
    pub reason: Option<String>,
    pub filled_qty: f64,
    pub avg_px: Option<f64>,
    /// Only the portfolios the caller can view.
    pub legs: Vec<ReportLeg>,
    /// Fees that stayed on the block portfolio.
    pub unsplit_fees: Vec<CurrencyAmount>,
}

/// Build the report. `None` when the order does not exist. Legs are limited to `viewable`.
pub async fn build(conn: &mut PgConnection, order_id: Uuid, viewable: &[Uuid]) -> Result<Option<Report>, sqlx::Error> {
    let head = sqlx::query(
        "SELECT os.side, os.status, os.cum_qty::float8 AS filled_qty, os.avg_px::float8 AS avg_px, \
                COALESCE(i.symbol, os.instrument_id) AS symbol \
         FROM order_state os LEFT JOIN instrument i ON i.id::text = os.instrument_id \
         WHERE os.order_id = $1",
    )
    .bind(order_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(head) = head else { return Ok(None) };

    let plan = sqlx::query("SELECT mode, status, reason FROM allocation_plan WHERE order_id = $1")
        .bind(order_id)
        .fetch_optional(&mut *conn)
        .await?;

    // Planned legs and booked allocations, joined by portfolio. A manual
    // allocation has booked rows and no plan leg.
    let rows = sqlx::query(
        "WITH planned AS ( \
             SELECT portfolio_id, weight, position FROM allocation_plan_leg WHERE order_id = $1), \
         booked AS ( \
             SELECT to_portfolio_id AS portfolio_id, sum(qty) AS qty, sum(qty * price) AS notional \
             FROM allocation WHERE order_id = $1 GROUP BY to_portfolio_id) \
         SELECT pf.id, pf.code, COALESCE(p.weight, 0)::float8 AS weight, \
                COALESCE(b.qty, 0)::float8 AS qty, \
                COALESCE(b.notional / NULLIF(b.qty, 0), 0)::float8 AS price, \
                COALESCE(b.notional, 0)::float8 AS notional \
         FROM planned p \
         FULL JOIN booked b ON b.portfolio_id = p.portfolio_id \
         JOIN portfolio pf ON pf.id = COALESCE(p.portfolio_id, b.portfolio_id) \
         WHERE pf.id = ANY($2) \
         ORDER BY p.position NULLS LAST, pf.code",
    )
    .bind(order_id)
    .bind(viewable)
    .fetch_all(&mut *conn)
    .await?;

    let fee_rows = sqlx::query(
        "SELECT to_portfolio_id, currency, sum(amount)::float8 AS amount FROM allocation_fee \
         WHERE order_id = $1 AND to_portfolio_id = ANY($2) \
         GROUP BY to_portfolio_id, currency ORDER BY currency",
    )
    .bind(order_id)
    .bind(viewable)
    .fetch_all(&mut *conn)
    .await?;

    let unsplit = sqlx::query(
        "SELECT f.currency, sum(f.amount)::float8 AS amount FROM order_fee f \
         WHERE f.order_id = $1 AND NOT EXISTS ( \
             SELECT 1 FROM allocation_fee a WHERE a.order_id = f.order_id AND a.fee_id = f.fee_id) \
         GROUP BY f.currency ORDER BY f.currency",
    )
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?;

    let legs = rows
        .iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let fees = fee_rows
                .iter()
                .filter(|f| f.get::<Uuid, _>("to_portfolio_id") == id)
                .map(|f| CurrencyAmount { currency: f.get("currency"), amount: f.get("amount") })
                .collect();
            ReportLeg {
                portfolio_id: id,
                portfolio_code: r.get("code"),
                weight: r.get("weight"),
                qty: r.get("qty"),
                price: r.get("price"),
                notional: r.get("notional"),
                fees,
            }
        })
        .collect();

    let (mode, status, reason) = match plan {
        Some(p) => (p.get("mode"), p.get("status"), p.get("reason")),
        None => {
            // Any booked row counts, also on portfolios the caller cannot view.
            let booked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM allocation WHERE order_id = $1)")
                .bind(order_id)
                .fetch_one(&mut *conn)
                .await?;
            ("manual".to_string(), if booked { "done" } else { "none" }.to_string(), None)
        }
    };
    Ok(Some(Report {
        order_id,
        symbol: head.get("symbol"),
        side: head.get("side"),
        mode,
        status,
        reason,
        filled_qty: head.get("filled_qty"),
        avg_px: head.get("avg_px"),
        legs,
        unsplit_fees: unsplit
            .iter()
            .map(|f| CurrencyAmount { currency: f.get("currency"), amount: f.get("amount") })
            .collect(),
    }))
}

/// A number with at most 8 decimals and no float noise.
fn num(x: f64) -> String {
    if !x.is_finite() {
        return String::new();
    }
    let r = (x * 1e8).round() / 1e8;
    if r == 0.0 { "0".into() } else { r.to_string() }
}

/// One text cell. A leading `= + - @` is neutralized, then the cell is quoted if it needs it.
fn text(s: &str) -> String {
    let guarded = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// Rows of one label: the numbers sit on the first row, one row per fee currency.
fn push_rows(out: &mut String, label: &str, nums: [String; 4], fees: &[CurrencyAmount]) {
    let blank = [String::new(), String::new(), String::new(), String::new()];
    let mut first = true;
    let none = [CurrencyAmount { currency: String::new(), amount: 0.0 }];
    let fees = if fees.is_empty() { &none[..] } else { fees };
    for f in fees {
        let n = if first { &nums } else { &blank };
        let (cur, amt) = if f.currency.is_empty() { (String::new(), String::new()) } else { (text(&f.currency), num(f.amount)) };
        out.push_str(&format!("{},{},{},{},{},{},{}\n", text(label), n[0], n[1], n[2], n[3], cur, amt));
        first = false;
    }
}

/// The TOTAL row covers the legs in the report only, so the legs the caller cannot view are left out.
pub fn to_csv(r: &Report) -> String {
    let mut out = String::from("portfolio,weight,qty,price,notional,fee_currency,fee\n");
    for l in &r.legs {
        let nums = [num(l.weight), num(l.qty), num(l.price), num(l.notional)];
        push_rows(&mut out, &l.portfolio_code, nums, &l.fees);
    }
    if !r.unsplit_fees.is_empty() {
        push_rows(&mut out, "UNSPLIT", Default::default(), &r.unsplit_fees);
    }

    // Quantities add up in integer units, so the total has no float noise.
    let units: i128 = r.legs.iter().map(|l| to_units(l.qty)).sum();
    let qty = from_units(units);
    let notional: f64 = r.legs.iter().map(|l| l.notional).sum();
    let price = if qty > 0.0 { notional / qty } else { 0.0 };
    let weight: f64 = r.legs.iter().map(|l| l.weight).sum();
    let mut totals: std::collections::BTreeMap<&str, f64> = Default::default();
    for f in r.legs.iter().flat_map(|l| &l.fees) {
        *totals.entry(&f.currency).or_default() += f.amount;
    }
    let fees: Vec<CurrencyAmount> =
        totals.into_iter().map(|(c, a)| CurrencyAmount { currency: c.to_string(), amount: a }).collect();
    push_rows(&mut out, "TOTAL", [num(weight), num(qty), num(price), num(notional)], &fees);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amt(c: &str, a: f64) -> CurrencyAmount {
        CurrencyAmount { currency: c.into(), amount: a }
    }

    fn leg(code: &str, weight: f64, qty: f64, price: f64, fees: Vec<CurrencyAmount>) -> ReportLeg {
        ReportLeg {
            portfolio_id: Uuid::new_v4(),
            portfolio_code: code.into(),
            weight,
            qty,
            price,
            notional: qty * price,
            fees,
        }
    }

    fn report(legs: Vec<ReportLeg>, unsplit: Vec<CurrencyAmount>) -> Report {
        Report {
            order_id: Uuid::new_v4(),
            symbol: "AAPL".into(),
            side: "buy".into(),
            mode: "weight".into(),
            status: "done".into(),
            reason: None,
            filled_qty: legs.iter().map(|l| l.qty).sum(),
            avg_px: Some(100.0),
            legs,
            unsplit_fees: unsplit,
        }
    }

    #[test]
    fn csv_has_header_leg_rows_and_total() {
        let r = report(
            vec![
                leg("A", 1.0, 6.0, 100.0, vec![amt("EUR", 0.1), amt("USD", 0.6)]),
                leg("B", 1.0, 4.0, 100.0, vec![amt("USD", 0.4)]),
            ],
            vec![],
        );
        let csv = to_csv(&r);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "portfolio,weight,qty,price,notional,fee_currency,fee");
        assert_eq!(lines[1], "A,1,6,100,600,EUR,0.1");
        assert_eq!(lines[2], "A,,,,,USD,0.6");
        assert_eq!(lines[3], "B,1,4,100,400,USD,0.4");
        assert_eq!(lines[4], "TOTAL,2,10,100,1000,EUR,0.1");
        assert_eq!(lines[5], "TOTAL,,,,,USD,1");
        assert_eq!(lines.len(), 6);
    }

    #[test]
    fn csv_quotes_commas_and_neutralizes_formulas() {
        let r = report(
            vec![
                leg("a,\"b\"", 1.0, 1.0, 1.0, vec![]),
                leg("=SUM(A1)", 1.0, 1.0, 1.0, vec![]),
                leg("@x", 1.0, 1.0, 1.0, vec![]),
                leg("two\nlines", 1.0, 1.0, 1.0, vec![amt("-1", -0.5)]),
            ],
            vec![],
        );
        let csv = to_csv(&r);
        assert!(csv.contains("\"a,\"\"b\"\"\",1,1,1,1,,\n"), "{csv}");
        assert!(csv.contains("\n'=SUM(A1),1,"), "{csv}");
        assert!(csv.contains("\n'@x,1,"), "{csv}");
        assert!(csv.contains("\"two\nlines\",1,1,1,1,'-1,-0.5\n"), "{csv}");
    }

    #[test]
    fn csv_guards_tab_and_cr_and_blanks_non_finite_numbers() {
        let r = report(vec![leg("\tx", 1.0, f64::INFINITY, 1.0, vec![])], vec![]);
        let csv = to_csv(&r);
        assert!(csv.contains("\n'\tx,1,,1,"), "{csv}");
        assert!(!csv.contains("inf"), "{csv}");
    }

    #[test]
    fn csv_total_equals_filled_qty() {
        // 0.1 + 0.2 must not print as 0.30000000000000004.
        let r = report(vec![leg("A", 1.0, 0.1, 10.0, vec![]), leg("B", 1.0, 0.2, 10.0, vec![])], vec![]);
        let csv = to_csv(&r);
        assert!(csv.lines().last().unwrap().starts_with("TOTAL,2,0.3,10,3,"), "{csv}");
    }

    #[test]
    fn csv_lists_unsplit_fees_before_the_total() {
        let r = report(vec![leg("A", 1.0, 1.0, 1.0, vec![])], vec![amt("BTC", 0.00001)]);
        let csv = to_csv(&r);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[2], "UNSPLIT,,,,,BTC,0.00001");
        assert!(lines[3].starts_with("TOTAL,"));
    }

    use crate::allocations::plan::save_plan;
    use crate::allocations::split::{Leg, Mode};
    use crate::execution::tests::{remove_seeded, seeded_order};
    use crate::handlers::tests::test_pool;
    use sqlx::PgPool;

    struct Seed {
        order: Uuid,
        staging: Uuid,
        instrument: String,
        kids: Vec<Uuid>,
    }

    /// A filled block of 10 at 100 with a 60/40 weight plan over two children.
    async fn seed(pool: &PgPool, with_plan: bool) -> Seed {
        let (order, staging, instrument) = seeded_order(pool, 0).await;
        sqlx::query("UPDATE order_state SET side = 'buy', status = 'filled', cum_qty = 10, avg_px = 100 WHERE order_id = $1")
            .bind(order)
            .execute(pool)
            .await
            .unwrap();
        let mut kids = Vec::new();
        for _ in 0..2 {
            kids.push(crate::strategies::test_support::portfolio(pool).await);
        }
        if with_plan {
            let legs = [
                Leg { portfolio_id: kids[0], weight: 60.0, residual: false },
                Leg { portfolio_id: kids[1], weight: 40.0, residual: true },
            ];
            let mut tx = pool.begin().await.unwrap();
            save_plan(&mut tx, order, Mode::Percent, &legs, Uuid::new_v4()).await.unwrap();
            tx.commit().await.unwrap();
        }
        Seed { order, staging, instrument, kids }
    }

    async fn book(pool: &PgPool, s: &Seed, to: Uuid, qty: f64) {
        sqlx::query(
            "INSERT INTO allocation (order_id, from_portfolio_id, to_portfolio_id, instrument_id, qty, price) \
             VALUES ($1, $2, $3, $4, $5, 100)",
        )
        .bind(s.order)
        .bind(s.staging)
        .bind(to)
        .bind(&s.instrument)
        .bind(qty)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn fee(pool: &PgPool, s: &Seed, id: &str, amount: f64, effect: &str, split_to: Option<Uuid>) {
        sqlx::query(
            "INSERT INTO order_fee (order_id, fee_id, portfolio_id, instrument_id, amount, currency, effect) \
             VALUES ($1, $2, $3, $4, $5, 'USD', $6)",
        )
        .bind(s.order)
        .bind(id)
        .bind(s.staging)
        .bind(&s.instrument)
        .bind(amount)
        .bind(effect)
        .execute(pool)
        .await
        .unwrap();
        if let Some(to) = split_to {
            sqlx::query(
                "INSERT INTO allocation_fee (order_id, fee_id, to_portfolio_id, from_portfolio_id, instrument_id, amount, currency) \
                 VALUES ($1, $2, $3, $4, $5, $6, 'USD')",
            )
            .bind(s.order)
            .bind(id)
            .bind(to)
            .bind(s.staging)
            .bind(&s.instrument)
            .bind(amount)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn clean(pool: &PgPool, s: &Seed) {
        sqlx::query("DELETE FROM allocation_fee WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM allocation_plan WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        remove_seeded(pool, s.order).await;
    }

    async fn report_of(pool: &PgPool, s: &Seed, viewable: &[Uuid]) -> Report {
        let mut conn = pool.acquire().await.unwrap();
        build(&mut conn, s.order, viewable).await.unwrap().unwrap()
    }

    #[tokio::test]
    #[ignore]
    async fn report_lists_children_qty_price_and_fee_share() {
        let pool = test_pool().await;
        let s = seed(&pool, true).await;
        sqlx::query("UPDATE allocation_plan SET status = 'done' WHERE order_id = $1").bind(s.order).execute(&pool).await.unwrap();
        book(&pool, &s, s.kids[0], 6.0).await;
        book(&pool, &s, s.kids[1], 4.0).await;
        fee(&pool, &s, "f1", 1.0, "quote", Some(s.kids[0])).await;
        fee(&pool, &s, "f1b", 0.5, "quote", Some(s.kids[1])).await;
        let r = report_of(&pool, &s, &s.kids).await;
        assert_eq!((r.mode.as_str(), r.status.as_str(), r.side.as_str()), ("percent", "done", "buy"));
        assert_eq!((r.filled_qty, r.avg_px), (10.0, Some(100.0)));
        assert_eq!(r.legs.len(), 2);
        let (a, b) = (&r.legs[0], &r.legs[1]);
        assert_eq!((a.portfolio_id, a.weight, a.qty, a.price, a.notional), (s.kids[0], 60.0, 6.0, 100.0, 600.0));
        assert_eq!((b.portfolio_id, b.weight, b.qty), (s.kids[1], 40.0, 4.0));
        assert_eq!(a.fees, vec![CurrencyAmount { currency: "USD".into(), amount: 1.0 }]);
        assert_eq!(b.fees[0].amount, 0.5);
        assert!(r.unsplit_fees.is_empty());
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn report_hides_children_the_caller_cannot_view() {
        let pool = test_pool().await;
        let s = seed(&pool, true).await;
        book(&pool, &s, s.kids[0], 6.0).await;
        book(&pool, &s, s.kids[1], 4.0).await;
        fee(&pool, &s, "f1", 1.0, "quote", Some(s.kids[0])).await;
        fee(&pool, &s, "f2", 1.0, "quote", Some(s.kids[1])).await;
        let r = report_of(&pool, &s, &s.kids[1..]).await;
        assert_eq!(r.legs.len(), 1);
        assert_eq!(r.legs[0].portfolio_id, s.kids[1]);
        assert_eq!(r.legs[0].fees.len(), 1);
        assert!(report_of(&pool, &s, &[]).await.legs.is_empty());
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn report_for_a_pending_block_shows_weights_and_no_qty() {
        let pool = test_pool().await;
        let s = seed(&pool, true).await;
        let r = report_of(&pool, &s, &s.kids).await;
        assert_eq!(r.status, "pending");
        assert_eq!(r.legs.iter().map(|l| (l.weight, l.qty, l.price)).collect::<Vec<_>>(), vec![(60.0, 0.0, 0.0), (40.0, 0.0, 0.0)]);
        assert!(r.legs.iter().all(|l| l.fees.is_empty()));
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn a_failed_plan_shows_its_reason() {
        let pool = test_pool().await;
        let s = seed(&pool, true).await;
        sqlx::query("UPDATE allocation_plan SET status = 'failed', reason = 'staging short' WHERE order_id = $1")
            .bind(s.order)
            .execute(&pool)
            .await
            .unwrap();
        let r = report_of(&pool, &s, &s.kids).await;
        assert_eq!((r.status.as_str(), r.reason.as_deref()), ("failed", Some("staging short")));
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn unsplit_base_fee_is_listed() {
        let pool = test_pool().await;
        let s = seed(&pool, true).await;
        book(&pool, &s, s.kids[0], 10.0).await;
        fee(&pool, &s, "q", 1.0, "quote", Some(s.kids[0])).await;
        fee(&pool, &s, "b1", 0.25, "base", None).await;
        fee(&pool, &s, "b2", 0.5, "base", None).await;
        let r = report_of(&pool, &s, &s.kids).await;
        assert_eq!(r.unsplit_fees, vec![CurrencyAmount { currency: "USD".into(), amount: 0.75 }]);
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn manual_allocations_without_a_plan_appear() {
        let pool = test_pool().await;
        let s = seed(&pool, false).await;
        book(&pool, &s, s.kids[0], 3.0).await;
        book(&pool, &s, s.kids[0], 2.0).await;
        let r = report_of(&pool, &s, &s.kids).await;
        assert_eq!((r.mode.as_str(), r.status.as_str()), ("manual", "done"));
        assert_eq!(r.legs.len(), 1);
        assert_eq!((r.legs[0].qty, r.legs[0].price, r.legs[0].notional, r.legs[0].weight), (5.0, 100.0, 500.0, 0.0));
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn manual_status_is_done_even_when_the_booked_legs_are_hidden() {
        let pool = test_pool().await;
        let s = seed(&pool, false).await;
        book(&pool, &s, s.kids[0], 3.0).await;
        let r = report_of(&pool, &s, &s.kids[1..]).await;
        assert_eq!((r.status.as_str(), r.legs.len()), ("done", 0));
        clean(&pool, &s).await;
    }

    #[tokio::test]
    #[ignore]
    async fn an_unknown_order_has_no_report() {
        let pool = test_pool().await;
        let mut conn = pool.acquire().await.unwrap();
        assert!(build(&mut conn, Uuid::new_v4(), &[]).await.unwrap().is_none());
    }
}
