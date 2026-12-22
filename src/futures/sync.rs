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
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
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
    registry::register(&JOB);
    tokio::time::sleep(FIRST_RUN_DELAY).await;
    loop {
        registry::run(JOB.name, || async {
            let result = sync_roots(&state).await;
            match &result {
                Ok(r) => tracing::info!(roots = r.roots, contracts = r.contracts, skipped = ?r.skipped, "futures sync done"),
                Err(e) => tracing::error!(error = %e, "futures sync failed"),
            }
            pass_of(&result)
        })
        .await;
        tokio::time::sleep(INTERVAL).await;
    }
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "futures_sync",
    title: "Futures contracts",
    description: "Pulls the listed contracts of each future root.",
    schedule: Schedule::Every(INTERVAL),
};

fn pass_of(result: &Result<SyncReport, String>) -> Pass {
    match result {
        Ok(r) if r.skipped.is_empty() => Pass::done(format!("{} roots, {} contracts", r.roots, r.contracts)),
        Ok(r) => Pass::done(format!("{} roots, {} contracts, {} skipped", r.roots, r.contracts, r.skipped.len())),
        Err(e) => Pass::failed(e.clone()),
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

    #[test]
    fn futures_sync_note_lists_skipped() {
        let r = |skipped: &[&str]| SyncReport { roots: 5, contracts: 31, skipped: skipped.iter().map(|s| s.to_string()).collect() };
        assert_eq!(pass_of(&Ok(r(&[]))), Pass::done("5 roots, 31 contracts"));
        assert_eq!(pass_of(&Ok(r(&["ES: no source", "NQ: x"]))), Pass::done("5 roots, 31 contracts, 2 skipped"));
        assert_eq!(pass_of(&Err("db down".into())), Pass::failed("db down"));
    }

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
            multiplier: 50.0,
            last_trade: Some(day),
            last_trade_at: Some(day.and_hms_opt(14, 30, 0).unwrap().and_utc()),
            strike: None,
            right: None,
        }
    }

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

    /// Two active roots of the test's own on XCME (`<A>` and `<B>`), and a
    /// conId base no other test uses. Tests run concurrently against one
    /// database, so nothing here touches a seeded root or a fixed symbol.
    struct Roots {
        a: String,
        b: String,
        con: i64,
    }

    impl Roots {
        async fn create(pool: &PgPool) -> Roots {
            let tag = uuid::Uuid::new_v4().simple().to_string().to_uppercase();
            let roots = Roots {
                a: format!("Y{}", &tag[..5]),
                b: format!("Y{}", &tag[5..10]),
                con: 990_000_000_000 + (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64 * 10,
            };
            for code in [&roots.a, &roots.b] {
                sqlx::query(
                    "INSERT INTO future_root (code, venue, name, asset_class, currency, broker_symbol, broker_exchange, \
                                              contract_months, roll_offset_days, roll_warn_days) \
                     VALUES ($1, 'XCME', 'Test root', 'INDEX', 'USD', $1, 'CME', 'HMUZ', 8, 3)",
                )
                .bind(code)
                .execute(pool)
                .await
                .unwrap();
            }
            roots
        }

        /// (futures, IBKR mappings, derivative rows) of the test's roots only.
        async fn counts(&self, pool: &PgPool) -> (i64, i64, i64) {
            let n = |sql: &'static str| async move {
                sqlx::query_scalar::<_, i64>(sql).bind(&self.a).bind(&self.b).fetch_one(pool).await.unwrap()
            };
            (
                n("SELECT count(*) FROM instrument i JOIN instrument_derivative d ON d.instrument_id = i.id \
                   WHERE i.instrument_class = 'FUTURE' AND d.underlying_symbol IN ($1, $2)").await,
                n("SELECT count(*) FROM broker_instrument b JOIN instrument_derivative d ON d.instrument_id = b.instrument_id \
                   WHERE b.broker_code = 'IBKR_TWS' AND d.underlying_symbol IN ($1, $2)").await,
                n("SELECT count(*) FROM instrument_derivative WHERE underlying_symbol IN ($1, $2)").await,
            )
        }

        async fn native_id(&self, pool: &PgPool, symbol: &str) -> String {
            sqlx::query_scalar(
                "SELECT b.native_id FROM broker_instrument b JOIN instrument i ON i.id = b.instrument_id \
                 WHERE b.broker_code = 'IBKR_TWS' AND i.symbol = $1 AND i.venue = 'XCME'",
            )
            .bind(symbol)
            .fetch_one(pool)
            .await
            .unwrap()
        }

        /// Skipped entries about the test's roots (other tests' roots may be skipped too).
        fn skipped<'a>(&self, report: &'a SyncReport) -> Vec<&'a String> {
            report.skipped.iter().filter(|s| s.starts_with(&self.a) || s.starts_with(&self.b)).collect()
        }

        async fn drop(self, pool: &PgPool) {
            sqlx::query("DELETE FROM instrument WHERE id IN (SELECT instrument_id FROM instrument_derivative WHERE underlying_symbol IN ($1, $2))")
                .bind(&self.a).bind(&self.b).execute(pool).await.unwrap();
            sqlx::query("DELETE FROM future_root WHERE code IN ($1, $2)").bind(&self.a).bind(&self.b).execute(pool).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn sync_upserts_every_listed_contract_of_each_root() {
        let pool = isolated_pool().await;
        let r = Roots::create(&pool).await;
        let (az6, ah7, bz6) = (format!("{}Z6", r.a), format!("{}H7", r.a), format!("{}Z6", r.b));
        let first = fut(r.con + 1, &r.a, &az6, 2036, 12, 18);
        let at = first.last_trade_at;
        let fake = Listed(vec![
            first,
            fut(r.con + 2, &r.a, &ah7, 2037, 3, 19),
            fut(r.con + 3, &r.b, &bz6, 2036, 12, 18),
            // already expired: dropped, not saved
            fut(r.con + 4, &r.a, &format!("{}H0", r.a), 2020, 3, 20),
        ]);
        let report = sync_roots(&state(&pool, fake)).await.unwrap();
        // Every active root is asked; only the test's two answer (3 live contracts).
        assert!(report.roots >= 2, "{report:?}");
        assert_eq!(report.contracts, 3, "{report:?}");
        assert!(r.skipped(&report).is_empty(), "{report:?}");

        let (class, size, under, expires): (String, Option<f64>, String, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT i.instrument_class, i.contract_size::float8, d.underlying_symbol, d.expires_at \
             FROM instrument i JOIN instrument_derivative d ON d.instrument_id = i.id \
             WHERE i.symbol = $1 AND i.venue = 'XCME'",
        )
        .bind(&az6)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((class.as_str(), size, under.as_str(), expires), ("FUTURE", Some(50.0), r.a.as_str(), at));
        assert_eq!(r.native_id(&pool, &az6).await, (r.con + 1).to_string());
        assert_eq!(r.counts(&pool).await, (3, 3, 3), "the expired contract is not saved");
        r.drop(&pool).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn sync_is_idempotent() {
        let pool = isolated_pool().await;
        let r = Roots::create(&pool).await;
        let fake = Listed(vec![
            fut(r.con + 1, &r.a, &format!("{}Z6", r.a), 2036, 12, 18),
            fut(r.con + 2, &r.a, &format!("{}H7", r.a), 2037, 3, 19),
            fut(r.con + 3, &r.b, &format!("{}Z6", r.b), 2036, 12, 18),
        ]);
        let state = state(&pool, fake);
        sync_roots(&state).await.unwrap();
        assert_eq!(r.counts(&pool).await, (3, 3, 3));
        let again = sync_roots(&state).await.unwrap();
        assert_eq!(again.contracts, 3);
        assert_eq!(r.counts(&pool).await, (3, 3, 3));
        r.drop(&pool).await;
    }

    /// IBKR may re-issue a contract under a new conId; the next sync takes it,
    /// so the feed and routing do not keep using a dead id.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn sync_takes_a_new_con_id_for_a_mapped_contract() {
        let pool = isolated_pool().await;
        let r = Roots::create(&pool).await;
        let symbol = format!("{}Z6", r.a);
        sync_roots(&state(&pool, Listed(vec![fut(r.con + 1, &r.a, &symbol, 2036, 12, 18)]))).await.unwrap();
        assert_eq!(r.native_id(&pool, &symbol).await, (r.con + 1).to_string());
        sync_roots(&state(&pool, Listed(vec![fut(r.con + 9, &r.a, &symbol, 2036, 12, 18)]))).await.unwrap();
        assert_eq!(r.native_id(&pool, &symbol).await, (r.con + 9).to_string());
        assert_eq!(r.counts(&pool).await, (1, 1, 1), "still one contract, one mapping");
        r.drop(&pool).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_unmappable_contract_is_skipped_and_the_rest_save() {
        let pool = isolated_pool().await;
        let r = Roots::create(&pool).await;
        let mut bad = fut(r.con + 2, &r.a, "", 2037, 3, 19);
        bad.local_symbol.clear();
        let fake = Listed(vec![fut(r.con + 1, &r.a, &format!("{}Z6", r.a), 2036, 12, 18), bad]);
        let report = sync_roots(&state(&pool, fake)).await.unwrap();
        assert_eq!(report.contracts, 1);
        assert_eq!(r.skipped(&report).len(), 1, "{report:?}");
        r.drop(&pool).await;
    }
}
