//! Per-venue source policy: which data products serve a venue, in what order,
//! and whether each is enabled. Rows live in the `venue_source` table.
//! The product registry is `gateway::md::products`, which has no database code.

use std::collections::HashMap;

use gateway::md::contracts::ContractKindTag;
use gateway::md::products::{products, Product, ProductKind};
use sqlx::PgPool;

/// The policy as loaded: per venue, products in rank order.
#[derive(Default, Debug)]
pub struct VenuePolicy {
    venues: HashMap<String, Vec<Row>>,
}

#[derive(Debug)]
struct Row {
    product: String,
    rank: i32,
    enabled: bool,
}

impl VenuePolicy {
    pub async fn load(pool: &PgPool) -> Result<VenuePolicy, sqlx::Error> {
        let rows: Vec<(String, String, i32, bool)> =
            sqlx::query_as("SELECT venue, product, rank, enabled FROM venue_source ORDER BY venue, rank, product")
                .fetch_all(pool)
                .await?;
        let mut venues: HashMap<String, Vec<Row>> = HashMap::new();
        for (venue, product, rank, enabled) in rows {
            venues.entry(venue).or_default().push(Row { product, rank, enabled });
        }
        Ok(VenuePolicy { venues })
    }

    /// Build a policy from `(venue, product, rank, enabled)` rows, no DB.
    #[cfg(test)]
    pub fn from_rows(rows: &[(&str, &str, i32, bool)]) -> VenuePolicy {
        let mut venues: HashMap<String, Vec<Row>> = HashMap::new();
        for (venue, product, rank, enabled) in rows {
            venues.entry(venue.to_string()).or_default().push(Row {
                product: product.to_string(),
                rank: *rank,
                enabled: *enabled,
            });
        }
        VenuePolicy { venues }
    }

    /// Rank of `product` for `venue` (lower is preferred). None = not listed,
    /// disabled, or a product that prices a different market.
    pub fn rank(&self, venue: &str, product: &str) -> Option<usize> {
        let different_market = products().iter().any(|p| p.code == product && p.kind == ProductKind::DifferentMarket);
        if different_market {
            return None;
        }
        let row = self.venues.get(venue)?.iter().find(|r| r.product == product)?;
        row.enabled.then(|| row.rank.max(0) as usize)
    }

    /// Every listed product for `venue` with its enabled flag, best first.
    pub fn order(&self, venue: &str) -> Vec<(String, bool)> {
        self.venues
            .get(venue)
            .map(|rows| rows.iter().map(|r| (r.product.clone(), r.enabled)).collect())
            .unwrap_or_default()
    }
}

/// Whether a new row for `p` starts enabled on a venue whose derivatives markets list `listed` kinds.
/// It starts enabled if `p` has a quote or close source for this market.
/// It also starts enabled if `p` lists contracts of a kind in `listed`.
/// A contract list is not a price. A product for a different market may relay the list, but its prices stay out (`rank`).
fn starts_enabled(p: &Product, listed: &[ContractKindTag]) -> bool {
    let prices = p.kind != ProductKind::DifferentMarket && (p.quotes || p.closes);
    prices || p.contracts.iter().any(|k| listed.contains(k))
}

/// Inserts, per venue, the covering products that have no row yet.
/// Default order: own feed, broker relay, vendor, different market last.
/// [`starts_enabled`] sets the enabled flag. Existing rows stay unchanged.
/// Returns the number of rows inserted.
pub async fn seed(pool: &PgPool, venues: &[String]) -> Result<u64, sqlx::Error> {
    let registry = products();
    let markets = crate::derivative_markets::load(pool).await?;
    let mut inserted = 0;
    for venue in venues {
        let listed: Vec<ContractKindTag> = markets
            .iter()
            .filter(|m| &m.venue == venue)
            .map(|m| match m.kind {
                crate::derivative_markets::MarketKind::Options => ContractKindTag::Options,
                crate::derivative_markets::MarketKind::Futures => ContractKindTag::Futures,
            })
            .collect();
        let mut missing: Vec<_> = registry.iter().filter(|p| p.covers.venue(venue)).collect();
        // Stable: registry order breaks ties within a kind. Enum order is the default order.
        missing.sort_by_key(|p| match p.kind {
            ProductKind::OwnFeed => 0,
            ProductKind::BrokerRelay => 1,
            ProductKind::Vendor => 2,
            ProductKind::DifferentMarket => 3,
        });
        let mut next: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(rank) + 1, 0) FROM venue_source WHERE venue = $1")
            .bind(venue)
            .fetch_one(pool)
            .await?;
        for p in missing {
            let r = sqlx::query(
                "INSERT INTO venue_source (venue, product, rank, enabled) VALUES ($1, $2, $3, $4) ON CONFLICT (venue, product) DO NOTHING",
            )
            .bind(venue)
            .bind(p.code)
            .bind(next)
            .bind(starts_enabled(p, &listed))
            .execute(pool)
            .await?;
            if r.rows_affected() > 0 {
                next += 1;
                inserted += 1;
            }
        }
    }
    Ok(inserted)
}

/// Seeds the default rows of every venue that has active listings and no rows.
/// Such a venue appears after boot, for example from an import or a new position.
/// Then reloads `policy` through its shared reload path.
/// Venues the policy already lists cost no query beyond the venue read.
/// Returns the number of rows inserted.
pub async fn seed_new_venues(pool: &PgPool, policy: &crate::mark_router::PolicyHandle) -> Result<u64, sqlx::Error> {
    let venues: Vec<String> = sqlx::query_scalar("SELECT DISTINCT venue FROM instrument WHERE status = 'ACTIVE'")
        .fetch_all(pool)
        .await?;
    let current = policy.current();
    let registry = products();
    let new: Vec<String> = venues
        .into_iter()
        .filter(|v| current.order(v).is_empty() && registry.iter().any(|p| p.covers.venue(v)))
        .collect();
    if new.is_empty() {
        return Ok(0);
    }
    let inserted = seed(pool, &new).await?;
    if inserted > 0 {
        policy.reload(pool).await?;
    }
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::PgPool;

    static DB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn isolated_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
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

    async fn clear(pool: &PgPool) {
        sqlx::query("DELETE FROM venue_source").execute(pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn seed_orders_own_feed_then_broker_then_vendor() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        clear(&pool).await;
        let n = seed(&pool, &["XNAS".into(), "OPRA".into(), "BINANCE".into()]).await.unwrap();
        assert_eq!(n, 10);
        let p = VenuePolicy::load(&pool).await.unwrap();
        // broker relay, vendors, then different markets (disabled)
        let t = |c: &str, on: bool| (c.to_string(), on);
        assert_eq!(
            p.order("XNAS"),
            vec![
                t("IBKR_TWS", true),
                t("DATABENTO_EQUS_MINI", false),
                t("DATABENTO_EQUS_SUMMARY", false),
                t("ALPACA", false),
                t("DATABENTO_XNAS_ITCH", false),
                t("DATABENTO_XNAS_BASIC", false),
            ]
        );
        // OPRA lists options: Alpaca relays that list (enabled) though it never prices OPRA.
        assert_eq!(p.order("OPRA"), vec![t("IBKR_TWS", true), t("DATABENTO", true), t("ALPACA", true)]);
        assert_eq!(p.rank("OPRA", "ALPACA"), None, "no prices from a different market");
        assert_eq!(p.order("BINANCE"), vec![("BINANCE".to_string(), true)]);
        assert_eq!(seed(&pool, &["XNAS".into()]).await.unwrap(), 0, "idempotent");
    }

    /// A venue first listed after boot gets its rows and the running policy
    /// sees them, without a restart.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_venue_listed_after_boot_is_seeded_and_reloaded() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        clear(&pool).await;
        let symbol = format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNAS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol).fetch_one(&pool).await.unwrap();
        let handle = crate::mark_router::PolicyHandle::new();
        let changes = handle.subscribe();

        let n = seed_new_venues(&pool, &handle).await.unwrap();

        assert!(n >= 2, "XNAS: IBKR and Alpaca rows ({n})");
        assert_eq!(handle.current().rank("XNAS", "IBKR_TWS"), Some(0));
        assert!(changes.has_changed().unwrap(), "reloaded through the handle");
        assert_eq!(seed_new_venues(&pool, &handle).await.unwrap(), 0, "idempotent");
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[test]
    fn a_contract_lister_starts_enabled_only_where_its_kind_is_listed() {
        let get = |code: &str| products().into_iter().find(|p| p.code == code).unwrap();
        let alpaca = get("ALPACA");
        assert!(starts_enabled(&alpaca, &[ContractKindTag::Options]), "OPRA lists options");
        assert!(!starts_enabled(&alpaca, &[]), "XNAS lists none: a different market stays off");
        assert!(!starts_enabled(&alpaca, &[ContractKindTag::Futures]));
        assert!(starts_enabled(&get("IBKR_TWS"), &[]), "it prices the venue");
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn seed_keeps_a_user_order() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        clear(&pool).await;
        sqlx::query("INSERT INTO venue_source (venue, product, rank, enabled) VALUES ('XNAS','ALPACA',0,true),('XNAS','IBKR_TWS',1,false)")
            .execute(&pool)
            .await
            .unwrap();
        // only the products without a row (the Databento datasets) are added, after them
        assert_eq!(seed(&pool, &["XNAS".into()]).await.unwrap(), 4);
        let p = VenuePolicy::load(&pool).await.unwrap();
        assert_eq!(p.order("XNAS")[..2], [("ALPACA".to_string(), true), ("IBKR_TWS".to_string(), false)]);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn disabled_and_different_market_have_no_rank() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        clear(&pool).await;
        seed(&pool, &["XNAS".into()]).await.unwrap();
        // Even a user-enabled DifferentMarket product never ranks.
        sqlx::query("UPDATE venue_source SET enabled = true WHERE venue='XNAS' AND product='ALPACA'").execute(&pool).await.unwrap();
        let p = VenuePolicy::load(&pool).await.unwrap();
        assert_eq!(p.rank("XNAS", "IBKR_TWS"), Some(0));
        assert_eq!(p.rank("XNAS", "ALPACA"), None);
        assert_eq!(p.rank("XNAS", "NOPE"), None);
        assert_eq!(p.rank("XXXX", "IBKR_TWS"), None);
        sqlx::query("UPDATE venue_source SET enabled = false WHERE venue='XNAS' AND product='IBKR_TWS'").execute(&pool).await.unwrap();
        let p = VenuePolicy::load(&pool).await.unwrap();
        assert_eq!(p.rank("XNAS", "IBKR_TWS"), None);
    }
}
