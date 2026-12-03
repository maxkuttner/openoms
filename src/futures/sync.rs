//! Daily sync of listed futures contracts: for each active `future_root`, ask
//! its market's contract source (the first capable product in the market's
//! Data feeds order) for every listed contract and store them.

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use gateway::md::contracts::{ContractKindTag, ListedContract};
use serde::Serialize;

use crate::admin::AdminError;
use crate::app_state::AppState;
use crate::contracts;
use crate::derivative_markets::{self, DerivativeMarket, MarketKind};
use crate::derivatives_api::{broker_code, capable_sources, root_instrument};

/// Delay before the first sync after boot, so broker sessions can come up.
const FIRST_RUN_DELAY: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// What one sync did.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct SyncReport {
    /// Active roots asked about.
    pub roots: usize,
    /// Contracts saved.
    pub contracts: usize,
    /// Roots or contracts that could not be stored, with the reason.
    pub skipped: Vec<String>,
}

#[derive(sqlx::FromRow)]
struct Root {
    code: String,
    venue: String,
}

/// Lists every contract of each active `future_root` through its market's
/// contract source and stores them (see `contracts::upsert`). A root with no
/// market or source, a root whose sources all fail, or a contract without an
/// exchange symbol, is reported in `skipped` and the rest still save.
pub async fn sync_roots(state: &AppState) -> Result<SyncReport, String> {
    let pool = state.pool();
    let roots: Vec<Root> = sqlx::query_as("SELECT code, venue FROM future_root WHERE status = 'ACTIVE' ORDER BY code")
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    let markets = derivative_markets::load(pool).await.map_err(|e| e.to_string())?;

    let mut report = SyncReport { roots: roots.len(), ..Default::default() };
    for root in &roots {
        let Some(market) = markets.iter().find(|m| m.kind == MarketKind::Futures && m.venue == root.venue) else {
            report.skipped.push(format!("{}: no futures market on {}", root.code, root.venue));
            continue;
        };
        let (product, listed) = match list_root(state, market, &root.code).await {
            Ok(Some(answer)) => answer,
            Ok(None) => {
                report.skipped.push(format!("{}: no contract source for {}", root.code, market.venue));
                continue;
            }
            Err(e) => {
                report.skipped.push(e);
                continue;
            }
        };
        for c in &listed {
            if let Err(why) = contracts::canonical_symbol(market, c) {
                report.skipped.push(format!("{}: {why}", root.code));
            }
        }
        let stored = contracts::upsert(pool, market, None, broker_code(product), &listed).await.map_err(|e| e.to_string())?;
        report.contracts += stored.inserted + stored.existing;
    }
    Ok(report)
}

/// The root's contracts from the first capable source that answers, with that
/// source's product; `None` when the market has no capable source.
async fn list_root(state: &AppState, market: &DerivativeMarket, root: &str) -> Result<Option<(&'static str, Vec<ListedContract>)>, String> {
    let mut last_error = None;
    for source in capable_sources(state, &market.venue, ContractKindTag::Futures) {
        match source.list(&market.venue, ContractKindTag::Futures, &root_instrument(root, &market.venue)).await {
            Ok(listed) => return Ok(Some((source.product(), listed))),
            Err(e) => last_error = Some(format!("{root}: {e}")),
        }
    }
    match last_error {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// Daily loop: first run 60 s after start, then every 24 h.
pub async fn run(state: AppState) {
    tokio::time::sleep(FIRST_RUN_DELAY).await;
    loop {
        match sync_roots(&state).await {
            Ok(r) => tracing::info!(roots = r.roots, contracts = r.contracts, skipped = ?r.skipped, "futures sync done"),
            Err(e) => tracing::error!(error = %e, "futures sync failed"),
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

#[utoipa::path(
    post, path = "/admin/futures/sync", tag = "admin",
    responses(
        (status = 200, description = "Contracts synced from each root's contract source", body = SyncReport),
        (status = 502, description = "A contract source or the database failed"),
    ),
    security(("bearer_token" = []))
)]
pub async fn sync_now(State(state): State<AppState>) -> Result<Json<SyncReport>, AdminError> {
    sync_roots(&state).await.map(Json).map_err(|e| AdminError::new(StatusCode::BAD_GATEWAY, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use chrono::{DateTime, NaiveDate, Utc};
    use gateway::connectors::ibkr_tws::client::{ContractQuery, SecType, TwsClient, TwsContract, TwsError};
    use gateway::connectors::ibkr_tws::contracts::IbkrContracts;
    use sqlx::PgPool;

    use crate::venue_sources::VenuePolicy;

    /// A state whose XCME order is IBKR, its contract source answering from `fake`.
    fn state(pool: &PgPool, fake: Listed) -> AppState {
        let state = crate::handlers::tests::test_app_state(pool.clone());
        state.venue_policy().set(VenuePolicy::from_rows(&[("XCME", "IBKR_TWS", 0, true)]));
        let client: Arc<dyn TwsClient> = Arc::new(fake);
        state.contract_sources().set(Arc::new(IbkrContracts::new(Arc::new(move || Some(client.clone())))));
        state
    }

    /// Answers `contract_details` from a list, filtered like IBKR does.
    struct Listed(Vec<TwsContract>);

    #[async_trait::async_trait]
    impl TwsClient for Listed {
        async fn contract_details(&self, q: &ContractQuery) -> Result<Vec<TwsContract>, TwsError> {
            Ok(self.0.iter().filter(|c| q.symbol.as_ref().is_none_or(|s| *s == c.symbol)).cloned().collect())
        }
        async fn next_order_id(&self) -> Result<i32, TwsError> { unimplemented!() }
        async fn place(&self, _: &gateway::connectors::ibkr_tws::client::TwsOrder) -> Result<(), TwsError> { unimplemented!() }
        async fn cancel(&self, _: i32) -> Result<(), TwsError> { unimplemented!() }
        async fn open_orders(&self) -> Result<Vec<(i32, String, gateway::connectors::ibkr_tws::client::TwsOrderState)>, TwsError> { unimplemented!() }
        async fn completed_orders(&self) -> Result<Vec<(i32, String, gateway::connectors::ibkr_tws::client::TwsOrderState)>, TwsError> { unimplemented!() }
        async fn executions(&self, _: &str, _: DateTime<Utc>) -> Result<Vec<gateway::connectors::ibkr_tws::client::TwsEvent>, TwsError> { unimplemented!() }
        async fn matching_symbols(&self, _: &str) -> Result<Vec<TwsContract>, TwsError> { unimplemented!() }
        async fn managed_accounts(&self) -> Result<Vec<String>, TwsError> { unimplemented!() }
        fn events(&self) -> tokio::sync::broadcast::Receiver<gateway::connectors::ibkr_tws::client::TwsEvent> { unimplemented!() }
        fn connected(&self) -> bool { true }
        fn shutdown(&self) {}
    }

    fn fut(con_id: i64, root: &str, local: &str, y: i32, m: u32, d: u32) -> TwsContract {
        let day = NaiveDate::from_ymd_opt(y, m, d).unwrap();
        TwsContract {
            con_id,
            symbol: root.into(),
            exchange: "CME".into(),
            primary_exchange: String::new(),
            currency: "USD".into(),
            min_tick: 0.25,
            lot_size: None,
            name: root.into(),
            isin: None,
            sec_type: SecType::Fut,
            local_symbol: local.into(),
            multiplier: if root == "ES" { 50.0 } else { 5.0 },
            last_trade: Some(day),
            last_trade_at: Some(day.and_hms_opt(14, 30, 0).unwrap().and_utc()),
            strike: None,
            right: None,
        }
    }

    /// The tests save the same rows; concurrent upserts would deadlock.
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

    async fn counts(pool: &PgPool) -> (i64, i64, i64) {
        let n = |sql: &'static str| async move { sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await.unwrap() };
        (
            n("SELECT count(*) FROM instrument WHERE instrument_class = 'FUTURE'").await,
            n("SELECT count(*) FROM broker_instrument WHERE broker_code = 'IBKR_TWS' AND native_id IN ('990005001','990005002','990005003')").await,
            n("SELECT count(*) FROM instrument_derivative").await,
        )
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn sync_upserts_every_listed_contract_of_each_root() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let esz6 = fut(990_005_001, "ES", "ESZ6", 2036, 12, 18);
        let at = esz6.last_trade_at;
        let fake = Listed(vec![
            esz6,
            fut(990_005_002, "ES", "ESH7", 2037, 3, 19),
            fut(990_005_003, "MES", "MESZ6", 2036, 12, 18),
            // already expired: dropped, not saved
            fut(990_005_004, "ES", "ESH0", 2020, 3, 20),
        ]);
        let report = sync_roots(&state(&pool, fake)).await.unwrap();
        assert_eq!((report.roots, report.contracts), (3, 3), "{report:?}");
        assert!(report.skipped.is_empty());

        let (class, size, under, expires): (String, Option<f64>, String, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT i.instrument_class, i.contract_size::float8, d.underlying_symbol, d.expires_at \
             FROM instrument i JOIN instrument_derivative d ON d.instrument_id = i.id \
             WHERE i.symbol = 'ESZ6' AND i.venue = 'XCME'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((class.as_str(), size, under.as_str(), expires), ("FUTURE", Some(50.0), "ES", at));
        let native: String = sqlx::query_scalar(
            "SELECT b.native_id FROM broker_instrument b JOIN instrument i ON i.id = b.instrument_id \
             WHERE b.broker_code = 'IBKR_TWS' AND i.symbol = 'ESZ6'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(native, "990005001");
        let expired: i64 = sqlx::query_scalar("SELECT count(*) FROM instrument WHERE symbol = 'ESH0'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(expired, 0);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn sync_is_idempotent() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let fake = Listed(vec![
            fut(990_005_001, "ES", "ESZ6", 2036, 12, 18),
            fut(990_005_002, "ES", "ESH7", 2037, 3, 19),
            fut(990_005_003, "MES", "MESZ6", 2036, 12, 18),
        ]);
        let state = state(&pool, fake);
        sync_roots(&state).await.unwrap();
        let before = counts(&pool).await;
        let again = sync_roots(&state).await.unwrap();
        assert_eq!(again.contracts, 3);
        assert_eq!(counts(&pool).await, before);
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_unmappable_contract_is_skipped_and_the_rest_save() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let mut bad = fut(990_005_002, "ES", "", 2037, 3, 19);
        bad.local_symbol.clear();
        let fake = Listed(vec![fut(990_005_001, "ES", "ESZ6", 2036, 12, 18), bad]);
        let report = sync_roots(&state(&pool, fake)).await.unwrap();
        assert_eq!(report.contracts, 1);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
    }
}
