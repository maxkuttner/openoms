//! The one place that moves a block order's fills to the child portfolios.
//! The fills stay on the block (staging) portfolio until here.
//! A transfer moves quantity at the block's average price. No child gets a fill event.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::split::{from_units, in_range, to_units};
use crate::domain::orders::state::{OrderSide, OrderStatus};

#[derive(Debug, Clone)]
pub(crate) struct Block {
    pub order_id: Uuid,
    pub portfolio_id: Uuid,
    pub instrument_id: String,
    pub side: OrderSide,
    pub status: OrderStatus,
    pub cum_qty: f64,
    pub avg_px: Option<f64>,
    pub lot: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Created {
    pub id: Uuid,
    pub to_portfolio_id: Uuid,
    pub qty: f64,
    pub price: f64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug)]
pub(crate) enum ApplyError {
    NotTerminal,
    NothingFilled,
    NoPrice,
    /// The new parts are more than the quantity not yet allocated.
    Over { left: f64 },
    /// The staging position holds less than the new parts.
    ShortStaging { have: f64 },
    /// A part is not a finite quantity, rounds to zero units, or targets the block portfolio.
    BadPart,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ApplyError {
    fn from(e: sqlx::Error) -> Self {
        ApplyError::Db(e)
    }
}

/// Load the block order and lock its row until the transaction ends.
pub(crate) async fn load_block(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Block>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT os.portfolio_id, os.instrument_id, os.side, os.status, \
                os.cum_qty::float8 AS cum_qty, os.avg_px::float8 AS avg_px, i.lot_size::float8 AS lot \
         FROM order_state os LEFT JOIN instrument i ON i.id::text = os.instrument_id \
         WHERE os.order_id = $1 FOR UPDATE OF os",
    )
    .bind(order_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(r) = row else { return Ok(None) };
    let bad = |e: crate::handlers::ApiError| sqlx::Error::Decode(e.message.into());
    Ok(Some(Block {
        order_id,
        portfolio_id: r.get("portfolio_id"),
        instrument_id: r.get("instrument_id"),
        side: crate::handlers::parse_order_side(r.get("side")).map_err(bad)?,
        status: crate::handlers::parse_order_status(r.get("status")).map_err(bad)?,
        cum_qty: r.get("cum_qty"),
        avg_px: r.get("avg_px"),
        lot: r.get("lot"),
    }))
}

/// Book `parts` (portfolio, quantity) from the block to the child portfolios.
/// It runs in the caller's transaction, which holds the block row (`load_block`).
/// All quantities are summed and compared in integer units (1e-8).
/// Each part is converted once and booked as that value.
pub(crate) async fn apply(
    tx: &mut PgConnection,
    block: &Block,
    parts: &[(Uuid, f64)],
) -> Result<Vec<Created>, ApplyError> {
    if !block.status.is_terminal() {
        return Err(ApplyError::NotTerminal);
    }
    if block.cum_qty <= 0.0 {
        return Err(ApplyError::NothingFilled);
    }
    let price = block.avg_px.ok_or(ApplyError::NoPrice)?;

    let bad = |(portfolio, qty): &(Uuid, f64)| {
        *portfolio == block.portfolio_id || !in_range(*qty) || *qty < 0.0 || to_units(*qty) == 0
    };
    if parts.iter().any(bad) {
        return Err(ApplyError::BadPart);
    }

    let mut touched: Vec<Uuid> = parts.iter().map(|p| p.0).collect();
    touched.push(block.portfolio_id);
    crate::positions::lock_positions(tx, &touched, &block.instrument_id).await?;

    let rows: Vec<f64> = sqlx::query_scalar("SELECT qty::float8 FROM allocation WHERE order_id = $1")
        .bind(block.order_id)
        .fetch_all(&mut *tx)
        .await?;
    let already: i128 = rows.into_iter().map(to_units).sum();
    let units: Vec<i128> = parts.iter().map(|p| to_units(p.1)).collect();
    let new: i128 = units.iter().sum();
    let left = to_units(block.cum_qty) - already;
    if new > left {
        return Err(ApplyError::Over { left: from_units(left.max(0)) });
    }

    let staging: Option<f64> =
        sqlx::query_scalar("SELECT net_qty::float8 FROM position WHERE portfolio_id = $1 AND instrument_id = $2")
            .bind(block.portfolio_id)
            .bind(&block.instrument_id)
            .fetch_optional(&mut *tx)
            .await?;
    // The staging side must match the block side: a buy block needs a long, a sell block a short.
    let held = match block.side {
        OrderSide::Buy => staging.unwrap_or(0.0),
        OrderSide::Sell => -staging.unwrap_or(0.0),
    };
    let have = held.max(0.0);
    if to_units(have) < new {
        return Err(ApplyError::ShortStaging { have });
    }

    let mut created = Vec::with_capacity(parts.len());
    for ((portfolio, _), u) in parts.iter().zip(units) {
        let qty = from_units(u);
        let row = sqlx::query(
            "INSERT INTO allocation (order_id, from_portfolio_id, to_portfolio_id, instrument_id, qty, price) \
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id, created_at",
        )
        .bind(block.order_id)
        .bind(block.portfolio_id)
        .bind(portfolio)
        .bind(&block.instrument_id)
        .bind(qty)
        .bind(price)
        .fetch_one(&mut *tx)
        .await?;
        crate::positions::persist_transfer(
            tx,
            block.portfolio_id,
            *portfolio,
            &block.instrument_id,
            block.side,
            qty,
            price,
        )
        .await?;
        created.push(Created {
            id: row.get("id"),
            to_portfolio_id: *portfolio,
            qty,
            price,
            created_at: row.get("created_at"),
        });
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::tests::{remove_seeded, seeded_order};
    use crate::handlers::tests::test_pool;
    use sqlx::PgPool;

    struct Seed {
        order: Uuid,
        staging: Uuid,
        instrument: String,
        kids: Vec<Uuid>,
    }

    /// A filled block of `qty` at 100 whose fills sit on staging, and `n` child portfolios.
    async fn seed(pool: &PgPool, qty: f64, staging_qty: f64, n: usize) -> Seed {
        let (order, staging, instrument) = seeded_order(pool, 0).await;
        sqlx::query(
            "UPDATE order_state SET side = 'buy', status = 'filled', cum_qty = $2, avg_px = 100 WHERE order_id = $1",
        )
        .bind(order)
        .bind(qty)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, $3, 100, 0)")
            .bind(staging)
            .bind(&instrument)
            .bind(staging_qty)
            .execute(pool)
            .await
            .unwrap();
        let mut kids = Vec::new();
        for _ in 0..n {
            kids.push(crate::strategies::test_support::portfolio(pool).await);
        }
        Seed { order, staging, instrument, kids }
    }

    async fn clean(pool: &PgPool, s: &Seed) {
        sqlx::query("DELETE FROM allocation WHERE order_id = $1").bind(s.order).execute(pool).await.unwrap();
        for p in s.kids.iter().chain([&s.staging]) {
            sqlx::query("DELETE FROM position WHERE portfolio_id = $1").bind(p).execute(pool).await.unwrap();
            sqlx::query("DELETE FROM kafka_position_outbox WHERE portfolio_id = $1").bind(p).execute(pool).await.unwrap();
        }
        remove_seeded(pool, s.order).await;
    }

    async fn run(pool: &PgPool, s: &Seed, parts: &[(Uuid, f64)]) -> Result<Vec<Created>, ApplyError> {
        let mut tx = pool.begin().await.unwrap();
        let block = load_block(&mut tx, s.order).await.unwrap().unwrap();
        let out = apply(&mut tx, &block, parts).await?;
        tx.commit().await.unwrap();
        Ok(out)
    }

    async fn net(pool: &PgPool, p: Uuid, inst: &str) -> (f64, f64) {
        sqlx::query_as("SELECT net_qty::float8, realized_pnl::float8 FROM position WHERE portfolio_id = $1 AND instrument_id = $2")
            .bind(p)
            .bind(inst)
            .fetch_optional(pool)
            .await
            .unwrap()
            .unwrap_or((0.0, 0.0))
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_child_gets_no_fill_event() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 10.0, 3).await;
        let parts = [(s.kids[0], 4.0), (s.kids[1], 3.0), (s.kids[2], 3.0)];
        run(&pool, &s, &parts).await.unwrap();
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM order_event e JOIN order_state os ON os.order_id = e.order_id WHERE os.portfolio_id = ANY($1)",
        )
        .bind(&s.kids)
        .fetch_one(&pool)
        .await
        .unwrap();
        let mut total = net(&pool, s.staging, &s.instrument).await.0;
        for k in &s.kids {
            total += net(&pool, *k, &s.instrument).await.0;
        }
        let units: i128 = sqlx::query_scalar::<_, f64>("SELECT qty::float8 FROM allocation WHERE order_id = $1")
            .bind(s.order)
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(to_units)
            .sum();
        clean(&pool, &s).await;
        assert_eq!(events, 0);
        assert!((total - 10.0).abs() < 1e-9);
        assert_eq!(units, to_units(10.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn apply_refuses_more_than_cum_qty() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 20.0, 2).await;
        run(&pool, &s, &[(s.kids[0], 6.0)]).await.unwrap();
        let again = run(&pool, &s, &[(s.kids[1], 4.5)]).await;
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM allocation WHERE order_id = $1")
            .bind(s.order)
            .fetch_one(&pool)
            .await
            .unwrap();
        clean(&pool, &s).await;
        assert!(matches!(again, Err(ApplyError::Over { left }) if (left - 4.0).abs() < 1e-9), "{again:?}");
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn applying_the_full_split_twice_books_nothing_the_second_time() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 10.0, 2).await;
        let parts = [(s.kids[0], 6.0), (s.kids[1], 4.0)];
        run(&pool, &s, &parts).await.unwrap();
        let again = run(&pool, &s, &parts).await;
        let kid = net(&pool, s.kids[0], &s.instrument).await.0;
        clean(&pool, &s).await;
        assert!(matches!(again, Err(ApplyError::Over { .. })));
        assert!((kid - 6.0).abs() < 1e-9);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn apply_refuses_when_staging_is_short() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 3.0, 1).await;
        let out = run(&pool, &s, &[(s.kids[0], 5.0)]).await;
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM allocation WHERE order_id = $1")
            .bind(s.order)
            .fetch_one(&pool)
            .await
            .unwrap();
        clean(&pool, &s).await;
        assert!(matches!(out, Err(ApplyError::ShortStaging { have }) if (have - 3.0).abs() < 1e-9), "{out:?}");
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn apply_refuses_an_open_block() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 10.0, 1).await;
        sqlx::query("UPDATE order_state SET status = 'partially_filled' WHERE order_id = $1").bind(s.order).execute(&pool).await.unwrap();
        let out = run(&pool, &s, &[(s.kids[0], 5.0)]).await;
        clean(&pool, &s).await;
        assert!(matches!(out, Err(ApplyError::NotTerminal)));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn transfer_realizes_no_pnl_on_staging() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 10.0, 1).await;
        sqlx::query("UPDATE position SET realized_pnl = 7 WHERE portfolio_id = $1").bind(s.staging).execute(&pool).await.unwrap();
        run(&pool, &s, &[(s.kids[0], 10.0)]).await.unwrap();
        let staging = net(&pool, s.staging, &s.instrument).await;
        let kid = net(&pool, s.kids[0], &s.instrument).await;
        clean(&pool, &s).await;
        assert_eq!(staging, (0.0, 7.0));
        assert_eq!(kid, (10.0, 0.0));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_sell_block_needs_a_short_staging_position() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 10.0, 1).await; // long staging
        sqlx::query("UPDATE order_state SET side = 'sell' WHERE order_id = $1").bind(s.order).execute(&pool).await.unwrap();
        let long = run(&pool, &s, &[(s.kids[0], 5.0)]).await;
        sqlx::query("UPDATE position SET net_qty = -10 WHERE portfolio_id = $1").bind(s.staging).execute(&pool).await.unwrap();
        let short = run(&pool, &s, &[(s.kids[0], 5.0)]).await;
        clean(&pool, &s).await;
        assert!(matches!(long, Err(ApplyError::ShortStaging { .. })), "{long:?}");
        assert!(short.is_ok(), "{short:?}");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn two_blocks_on_one_staging_book_cannot_borrow_each_others_fills() {
        let pool = test_pool().await;
        let a = seed(&pool, 4.0, 10.0, 1).await;
        // a second block, same staging portfolio and instrument, with 6 filled
        let b = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state SELECT (jsonb_populate_record(NULL::order_state, to_jsonb(os) || \
             jsonb_build_object('order_id', $2::uuid, 'client_order_id', $2::text, 'cum_qty', 6))).* \
             FROM order_state os WHERE order_id = $1",
        )
        .bind(a.order)
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
        let over = run(&pool, &a, &[(a.kids[0], 5.0)]).await;
        let ok = run(&pool, &a, &[(a.kids[0], 4.0)]).await;
        sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(b).execute(&pool).await.unwrap();
        clean(&pool, &a).await;
        assert!(matches!(over, Err(ApplyError::Over { .. })), "{over:?}");
        assert!(ok.is_ok());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn bad_parts_are_refused() {
        let pool = test_pool().await;
        let s = seed(&pool, 10.0, 10.0, 1).await;
        for parts in [
            vec![(s.staging, 1.0)],
            vec![(s.kids[0], 1e-10)],
            vec![(s.kids[0], f64::NAN)],
            vec![(s.kids[0], 1e300)],
        ] {
            let out = run(&pool, &s, &parts).await;
            assert!(matches!(out, Err(ApplyError::BadPart)), "{parts:?}: {out:?}");
        }
        clean(&pool, &s).await;
    }
}
