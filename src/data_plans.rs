//! Data plans: what market data each broker connection is entitled to, per
//! venue, and where that knowledge came from.
//!
//! Evidence is stored in `connection_entitlement`: `detected` rows from a
//! connector's plan check (Alpaca), `observed` rows from what a running feed
//! saw (IBKR). A connection's `data_plan` setting is `auto` (the newest
//! evidence wins) or a plan id its connector declares (that plan's grants,
//! source `manual`). Nothing known is `None`: callers behave as before.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use gateway::connectors::Connector;
use gateway::credentials::BrokerCredentials;
use gateway::md::plans::{Detected, Level, Observation, Observations, Plan};
use sqlx::PgPool;
use tracing::{info, warn};

use crate::app_state::AppState;
use crate::credentials::CredentialState;
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};

/// The setting that means "detect and observe".
pub const AUTO: &str = "auto";

/// How often observations are written, and how often detection re-runs.
const FLUSH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
const DETECT_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Where a resolved level came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Detected,
    Observed,
    Manual,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::Detected => "detected",
            Source::Observed => "observed",
            Source::Manual => "manual",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "detected" => Some(Source::Detected),
            "observed" => Some(Source::Observed),
            "manual" => Some(Source::Manual),
            _ => None,
        }
    }
}

/// One fact about a (connection, product, venue).
#[derive(Clone, Debug, PartialEq)]
pub struct Evidence {
    pub level: Level,
    pub source: Source,
    pub plan: Option<String>,
    pub reason: String,
    pub at: DateTime<Utc>,
}

pub(crate) fn parse_level(s: &str) -> Option<Level> {
    [Level::Realtime, Level::Delayed, Level::OtherMarket, Level::None].into_iter().find(|l| l.as_str() == s)
}

/// The entitlement for one venue under `setting`: a manual plan's grant for
/// `venue` (none if it grants nothing there, or is not one of `plans`), dated
/// `set_at` (when the setting was chosen; now if never recorded), or in
/// `auto` the newest evidence; `None` = unknown.
pub fn resolve(setting: &str, set_at: Option<DateTime<Utc>>, plans: &[Plan], venue: &str, evidence: &[Evidence]) -> Option<Evidence> {
    if setting != AUTO {
        let plan = plans.iter().find(|p| p.id == setting)?;
        let (_, level) = plan.grants.iter().find(|(mics, _)| mics.contains(&venue))?;
        return Some(Evidence {
            level: *level,
            source: Source::Manual,
            plan: Some(plan.id.to_string()),
            reason: format!("set to {}", plan.label),
            at: set_at.unwrap_or_else(Utc::now),
        });
    }
    evidence.iter().max_by_key(|e| e.at).cloned()
}

/// Whether `connector` can detect a plan. `detect_plan` builds a lazy future,
/// so asking with an empty credential and dropping it does nothing.
pub fn can_detect(connector: &dyn Connector) -> bool {
    let probe = BrokerCredentials::new(connector.manifest().credential_kind, serde_json::Map::new());
    // Bound, not returned directly: the future borrows `probe`, and a tail
    // expression's temporaries outlive the local (edition 2021).
    let can = connector.detect_plan("PAPER", &probe).is_some();
    can
}

/// Replace `connection`'s detected rows with what `d` grants under `product`.
/// Detections of one connection serialize (a Save's and a reload's can overlap).
pub async fn record_detected(pool: &PgPool, connection: &str, product: &str, d: &Detected) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('connection_entitlement:' || $1))")
        .bind(connection)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM connection_entitlement WHERE connection_code = $1 AND source = 'detected'")
        .bind(connection)
        .execute(&mut *tx)
        .await?;
    let at = Utc::now();
    for (venue, level) in &d.grants {
        sqlx::query(
            "INSERT INTO connection_entitlement (connection_code, product, venue, level, source, plan, reason, checked_at) \
             VALUES ($1, $2, $3, $4, 'detected', $5, $6, $7)",
        )
        .bind(connection)
        .bind(product)
        .bind(venue)
        .bind(level.as_str())
        .bind(d.plan)
        .bind(&d.reason)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Drop `connection`'s detected rows (its credential was cleared: what the
/// old key was entitled to no longer says anything). Observed rows stay.
pub async fn clear_detected(pool: &PgPool, connection: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM connection_entitlement WHERE connection_code = $1 AND source = 'detected'")
        .bind(connection)
        .execute(pool)
        .await?;
    Ok(())
}

/// Upsert one observation; false = skipped. An observation for a connection
/// that is not (or no longer) in `broker_connection` is skipped with a
/// warning: it has nowhere to attach.
pub async fn record_observed(pool: &PgPool, o: &Observation) -> sqlx::Result<bool> {
    let written = sqlx::query(
        "INSERT INTO connection_entitlement (connection_code, product, venue, level, source, plan, reason, checked_at) \
         SELECT $1, $2, $3, $4, 'observed', NULL, $5, $6 WHERE EXISTS (SELECT 1 FROM broker_connection WHERE code = $1) \
         ON CONFLICT (connection_code, product, venue, source) \
         DO UPDATE SET level = EXCLUDED.level, reason = EXCLUDED.reason, checked_at = EXCLUDED.checked_at",
    )
    .bind(&o.connection)
    .bind(o.product)
    .bind(&o.venue)
    .bind(o.level.as_str())
    .bind(&o.reason)
    .bind(o.at)
    .execute(pool)
    .await?;
    if written.rows_affected() == 0 {
        warn!(connection = %o.connection, product = o.product, venue = %o.venue, "entitlement observation for an unknown connection, skipped");
    }
    Ok(written.rows_affected() > 0)
}

/// Write a batch drained from `reg`. A failed write goes back to `reg` for the
/// next flush; a skipped one (unknown connection) is forgotten there, so the
/// feed's next report of it is written once the connection exists.
/// Returns how many were written and how many failed.
pub async fn flush(pool: &PgPool, reg: &Observations, batch: Vec<Observation>) -> (usize, usize) {
    let mut failed = Vec::new();
    let mut written = 0;
    for o in batch {
        match record_observed(pool, &o).await {
            Ok(true) => written += 1,
            Ok(false) => reg.forget(&o.connection, o.product, &o.venue),
            Err(e) => {
                warn!(connection = %o.connection, venue = %o.venue, error = %e, "could not store an entitlement observation; will retry");
                failed.push(o);
            }
        }
    }
    let failed_count = failed.len();
    reg.requeue(failed);
    (written, failed_count)
}

pub(crate) const FLUSH_JOB: JobSpec = JobSpec {
    name: "data_plan_flush",
    title: "Data entitlements",
    description: "Writes the data entitlements the feeds reported.",
    schedule: Schedule::Every(FLUSH_EVERY),
};

fn flush_pass_of((written, failed): (usize, usize)) -> Pass {
    if failed > 0 {
        Pass::failed(format!("{failed} of {} observations not written", written + failed))
    } else if written > 0 {
        Pass::done(format!("{written} observations written"))
    } else {
        Pass::Idle
    }
}

/// A connection's stored evidence, per (product, venue).
pub async fn evidence_of(pool: &PgPool, connection: &str) -> sqlx::Result<Vec<(String, String, Evidence)>> {
    let rows: Vec<(String, String, String, String, Option<String>, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT product, venue, level, source, plan, reason, checked_at FROM connection_entitlement \
         WHERE connection_code = $1 ORDER BY product, venue, source",
    )
    .bind(connection)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(product, venue, level, source, plan, reason, at)| {
            let e = Evidence { level: parse_level(&level)?, source: Source::parse(&source)?, plan, reason, at };
            Some((product, venue, e))
        })
        .collect())
}

/// The plans `broker_code`'s connector declares, and the product its plans price.
/// Assumes a connector's data product code is its connector code (true of
/// every connector that declares plans today: ALPACA).
pub fn plans_of(broker_code: &str) -> (&'static [Plan], Option<&'static str>) {
    match gateway::connectors::by_code(broker_code) {
        Some(c) => (c.data_plans(), Some(c.manifest().code)),
        None => (&[], None),
    }
}

/// The best resolved entitlement per (product, venue) across every connection,
/// in one pass over the stored evidence.
pub async fn entitlements(pool: &PgPool) -> sqlx::Result<HashMap<(String, String), Evidence>> {
    let connections: Vec<(String, String, String, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT code, broker_code, data_plan, data_plan_set_at FROM broker_connection").fetch_all(pool).await?;
    let rows: Vec<(String, String, String, String, String, Option<String>, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT connection_code, product, venue, level, source, plan, reason, checked_at FROM connection_entitlement",
    )
    .fetch_all(pool)
    .await?;
    let mut best: HashMap<(String, String), Evidence> = HashMap::new();
    for (code, broker_code, setting, set_at) in connections {
        let (plans, own_product) = plans_of(&broker_code);
        // Evidence per (product, venue); a manual plan speaks only for its own
        // connector's product, so its venues come from the plan, not the rows.
        let mut keys: HashSet<(String, String)> = HashSet::new();
        let mut evidence: HashMap<(String, String), Vec<Evidence>> = HashMap::new();
        for (c, product, venue, level, source, plan, reason, at) in &rows {
            if *c != code {
                continue;
            }
            let (Some(level), Some(source)) = (parse_level(level), Source::parse(source)) else { continue };
            let key = (product.clone(), venue.clone());
            keys.insert(key.clone());
            evidence.entry(key).or_default().push(Evidence { level, source, plan: plan.clone(), reason: reason.clone(), at: *at });
        }
        if setting != AUTO {
            keys.retain(|(product, _)| own_product == Some(product.as_str()));
            if let (Some(plan), Some(product)) = (plans.iter().find(|p| p.id == setting), own_product) {
                for (mics, _) in plan.grants {
                    keys.extend(mics.iter().map(|m| (product.to_string(), m.to_string())));
                }
            }
        }
        for key in keys {
            let found = evidence.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            if let Some(e) = resolve(&setting, set_at, plans, &key.1, found) {
                if best.get(&key).map_or(true, |b| (e.level, e.at) > (b.level, b.at)) {
                    best.insert(key, e);
                }
            }
        }
    }
    Ok(best)
}

/// Whether a resolved level rules a product out for a venue: known to carry
/// no data, or another market's. An unknown entitlement is allowed.
pub fn unentitled(level: Option<Level>) -> bool {
    matches!(level, Some(Level::None | Level::OtherMarket))
}

/// The best resolved level for `product` on `venue` across every connection.
#[cfg(test)]
pub async fn entitlement(pool: &PgPool, product: &str, venue: &str) -> sqlx::Result<Option<Evidence>> {
    Ok(entitlements(pool).await?.remove(&(product.to_string(), venue.to_string())))
}

/// Detect `creds`'s plan and, on success, store it as `connection`'s detected
/// evidence. `None` = the connector cannot detect. On `Err` nothing stored changes.
pub async fn detect_and_record(
    pool: &PgPool,
    connection: &str,
    env: &str,
    creds: &BrokerCredentials,
) -> Option<Result<Detected, String>> {
    let connector = gateway::connectors::by_credential_kind(&creds.kind)?;
    let detected = connector.detect_plan(env, creds)?.await;
    Some(match detected {
        Ok(d) => match record_detected(pool, connection, connector.manifest().code, &d).await {
            Ok(()) => Ok(d),
            Err(e) => Err(format!("detected, but could not store it: {e}")),
        },
        Err(e) => Err(e),
    })
}

/// Load one connection's environment and decoded credential.
async fn stored_credential(
    pool: &PgPool,
    master: Option<&crate::secrets::MasterKey>,
    connection: &str,
) -> Result<(String, BrokerCredentials), String> {
    let conns = crate::credentials::load_brokers(pool, master).await.map_err(|e| format!("could not read connections: {e}"))?;
    let conn = conns.into_iter().find(|c| c.code == connection).ok_or_else(|| format!("no connection {connection}"))?;
    let env = conn.environment.unwrap_or_else(|| "PAPER".into());
    match conn.credentials {
        CredentialState::Configured(c) => Ok((env, c)),
        CredentialState::Unconfigured => Err("no credential is stored for this connection".into()),
        CredentialState::Error(e) => Err(format!("stored credential could not be decrypted: {e}")),
    }
}

/// Run detection for one stored connection now.
pub async fn run_detect(state: &AppState, connection: &str) -> Result<Detected, String> {
    let master = crate::config::master_key(crate::config::load()).transpose().map_err(|e| format!("master key is invalid: {e}"))?;
    let (env, creds) = stored_credential(state.pool(), master.as_ref(), connection).await?;
    detect_and_record(state.pool(), connection, &env, &creds)
        .await
        .unwrap_or_else(|| Err("this connection's connector cannot detect its data plan".into()))
}

/// Detect every `auto` connection whose connector can.
/// Returns how many connections were detected and how many detections failed.
pub async fn detect_all(state: &AppState, master: Option<crate::secrets::MasterKey>) -> (usize, usize) {
    let codes: Vec<String> = match sqlx::query_scalar("SELECT code FROM broker_connection WHERE data_plan = $1 ORDER BY code")
        .bind(AUTO)
        .fetch_all(state.pool())
        .await
    {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "data plans: could not list connections");
            return (0, 1);
        }
    };
    let (mut detected, mut failed) = (0, 0);
    for code in codes {
        let Ok((env, creds)) = stored_credential(state.pool(), master.as_ref(), &code).await else { continue };
        match detect_and_record(state.pool(), &code, &env, &creds).await {
            None => {}
            Some(Ok(d)) => {
                info!(connection = %code, plan = ?d.plan, "data plan detected");
                detected += 1;
            }
            Some(Err(e)) => {
                warn!(connection = %code, error = %e, "data plan detection failed; stored evidence kept");
                failed += 1;
            }
        }
    }
    (detected, failed)
}

pub(crate) const DETECT_JOB: JobSpec = JobSpec {
    name: "data_plan_detect",
    title: "Data plan detection",
    description: "Detects the market data plan of each connection set to auto.",
    schedule: Schedule::Every(DETECT_EVERY),
};

fn detect_pass_of((detected, failed): (usize, usize)) -> Pass {
    let note = format!("{detected} detected, {failed} failed");
    if failed > 0 && detected == 0 {
        Pass::failed(note)
    } else {
        Pass::done(note)
    }
}

/// The boot task: write observations every few seconds; detect now and daily.
pub async fn run(state: AppState, master: Option<crate::secrets::MasterKey>) {
    let pool = state.pool().clone();
    registry::register(&FLUSH_JOB);
    registry::register(&DETECT_JOB);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        loop {
            tick.tick().await;
            let reg = gateway::md::plans::observations();
            registry::run(FLUSH_JOB.name, || async { flush_pass_of(flush(&pool, reg, reg.drain()).await) }).await;
        }
    });
    loop {
        registry::run(DETECT_JOB.name, || async { detect_pass_of(detect_all(&state, master.clone()).await) }).await;
        tokio::time::sleep(DETECT_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz_schema_tests::migrated_db;

    #[test]
    fn detect_pass_maps_counts() {
        assert_eq!(detect_pass_of((2, 1)), Pass::done("2 detected, 1 failed"));
        assert_eq!(detect_pass_of((0, 0)), Pass::done("0 detected, 0 failed"));
        assert_eq!(detect_pass_of((0, 2)), Pass::failed("0 detected, 2 failed"));
    }

    #[test]
    fn flush_pass_maps_to_idle_done_failed() {
        assert_eq!(flush_pass_of((0, 0)), Pass::Idle);
        assert_eq!(flush_pass_of((12, 0)), Pass::Done("12 observations written".into()));
        assert_eq!(flush_pass_of((2, 1)), Pass::Failed("1 of 3 observations not written".into()));
        assert_eq!(flush_pass_of((0, 1)), Pass::Failed("1 of 1 observations not written".into()));
    }

    const MICS: &[&str] = &["XNAS", "XNYS"];
    static PLANS: [Plan; 2] = [
        Plan { id: "basic", label: "Basic", grants: &[(MICS, Level::OtherMarket)] },
        Plan { id: "plus", label: "Plus", grants: &[(MICS, Level::Realtime)] },
    ];

    fn ev(level: Level, source: Source, mins_ago: i64) -> Evidence {
        Evidence { level, source, plan: None, reason: "r".into(), at: Utc::now() - chrono::Duration::minutes(mins_ago) }
    }

    #[test]
    fn unknown_changes_nothing() {
        assert_eq!(resolve(AUTO, None, &PLANS, "XNAS", &[]), None);
    }

    #[test]
    fn newest_evidence_wins() {
        let detected = ev(Level::OtherMarket, Source::Detected, 10);
        let observed = ev(Level::Realtime, Source::Observed, 1);
        let got = resolve(AUTO, None, &PLANS, "XNAS", &[detected, observed.clone()]).unwrap();
        assert_eq!(got, observed);
    }

    #[test]
    fn manual_beats_newer_evidence() {
        let observed = ev(Level::Realtime, Source::Observed, 0);
        let got = resolve("basic", None, &PLANS, "XNAS", &[observed]).unwrap();
        assert_eq!((got.level, got.source, got.plan.as_deref()), (Level::OtherMarket, Source::Manual, Some("basic")));
        assert_eq!(resolve("basic", None, &PLANS, "XLON", &[]), None, "a plan that grants nothing there");
        assert_eq!(resolve("gone", None, &PLANS, "XNAS", &[ev(Level::Delayed, Source::Observed, 0)]), None, "an unknown plan");
    }

    #[test]
    fn manual_age_is_the_set_time() {
        let set = Utc::now() - chrono::Duration::days(3);
        assert_eq!(resolve("basic", Some(set), &PLANS, "XNAS", &[]).unwrap().at, set);
        let unset = resolve("basic", None, &PLANS, "XNAS", &[]).unwrap().at;
        assert!(Utc::now() - unset < chrono::Duration::seconds(5), "never set: now");
    }

    /// A failed write goes back to the registry for the next flush (Ruling E:
    /// a local registry, never the process-global one).
    #[tokio::test]
    async fn failed_write_is_requeued() {
        let down = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_lazy("postgres://nobody:x@127.0.0.1:1/none")
            .unwrap();
        let reg = gateway::md::plans::Observations::default();
        reg.report(obs("IBKR_TWS-PAPER", "XNAS", Level::Delayed));
        assert_eq!(flush(&down, &reg, reg.drain()).await, (0, 1));
        let retry = reg.drain();
        assert_eq!(retry.len(), 1, "retried on the next flush");
        assert_eq!((retry[0].connection.as_str(), retry[0].level), ("IBKR_TWS-PAPER", Level::Delayed));
    }

    #[test]
    fn only_alpaca_detects() {
        assert!(can_detect(gateway::connectors::by_code("ALPACA").unwrap()));
        assert!(!can_detect(gateway::connectors::by_code("IBKR_TWS").unwrap()));
    }

    async fn connection(pool: &PgPool, code: &str, broker: &str, env: &str) {
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, $3, 'ACTIVE')")
            .bind(code)
            .bind(broker)
            .bind(env)
            .execute(pool)
            .await
            .unwrap();
    }

    fn obs(connection: &str, venue: &str, level: Level) -> Observation {
        Observation { connection: connection.into(), product: "IBKR_TWS", venue: venue.into(), level, reason: "seen".into(), at: Utc::now() }
    }

    async fn rows(pool: &PgPool, code: &str) -> Vec<(String, String, String, String)> {
        sqlx::query_as("SELECT product, venue, level, source FROM connection_entitlement WHERE connection_code = $1 ORDER BY product, venue, source")
            .bind(code)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn detected_rows_replace_and_cascade() {
        let pool = migrated_db().await;
        connection(&pool, "ALPACA-T", "ALPACA", "PAPER").await;
        let basic = Detected { plan: Some("basic"), grants: vec![("XNAS".into(), Level::OtherMarket), ("XNYS".into(), Level::OtherMarket)], reason: "refused".into() };
        record_detected(&pool, "ALPACA-T", "ALPACA", &basic).await.unwrap();
        let plus = Detected { plan: Some("algo_trader_plus"), grants: vec![("XNAS".into(), Level::Realtime)], reason: "allowed".into() };
        record_detected(&pool, "ALPACA-T", "ALPACA", &plus).await.unwrap();
        assert_eq!(rows(&pool, "ALPACA-T").await, [("ALPACA".into(), "XNAS".into(), "realtime".into(), "detected".into())]);

        sqlx::query("DELETE FROM broker_connection WHERE code = 'ALPACA-T'").execute(&pool).await.unwrap();
        assert!(rows(&pool, "ALPACA-T").await.is_empty(), "rows go with the connection");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn best_level_across_connections() {
        let pool = migrated_db().await;
        connection(&pool, "IBKR_TWS-PAPER", "IBKR_TWS", "PAPER").await;
        connection(&pool, "IBKR_TWS-LIVE", "IBKR_TWS", "LIVE").await;
        let reg = Observations::default();
        let got = flush(&pool, &reg, vec![obs("IBKR_TWS-PAPER", "XNAS", Level::Delayed), obs("IBKR_TWS-LIVE", "XNAS", Level::Realtime)]).await;
        assert_eq!(got, (2, 0));
        let best = entitlement(&pool, "IBKR_TWS", "XNAS").await.unwrap().unwrap();
        assert_eq!((best.level, best.source), (Level::Realtime, Source::Observed));
        assert_eq!(entitlement(&pool, "IBKR_TWS", "XNYS").await.unwrap(), None, "nothing known");

        // A change is an upsert, not a second row.
        flush(&pool, &reg, vec![obs("IBKR_TWS-LIVE", "XNAS", Level::Delayed)]).await;
        assert_eq!(rows(&pool, "IBKR_TWS-LIVE").await, [("IBKR_TWS".into(), "XNAS".into(), "delayed".into(), "observed".into())]);
    }

    /// Ruling A: an unknown connection never fails the flush.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn observation_for_unknown_connection_is_skipped() {
        let pool = migrated_db().await;
        connection(&pool, "IBKR_TWS-PAPER", "IBKR_TWS", "PAPER").await;
        assert!(!record_observed(&pool, &obs("NOPE", "XNAS", Level::Delayed)).await.unwrap());
        flush(&pool, &Observations::default(), vec![obs("NOPE", "XNAS", Level::Delayed), obs("IBKR_TWS-PAPER", "XNAS", Level::Delayed)]).await;
        assert_eq!(rows(&pool, "IBKR_TWS-PAPER").await.len(), 1, "the rest of the batch is written");
        assert!(rows(&pool, "NOPE").await.is_empty());
    }

    /// Two detections of one connection at once (Save's and a reload's) both
    /// succeed and leave one of the two row sets, never a mix.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn concurrent_detections_both_succeed() {
        let pool = migrated_db().await;
        connection(&pool, "ALPACA-T", "ALPACA", "PAPER").await;
        let a = Detected { plan: Some("basic"), grants: vec![("XNAS".into(), Level::OtherMarket), ("XNYS".into(), Level::OtherMarket)], reason: "refused".into() };
        let b = Detected { plan: Some("algo_trader_plus"), grants: vec![("XNAS".into(), Level::Realtime), ("XNYS".into(), Level::Realtime)], reason: "allowed".into() };
        for _ in 0..20 {
            let (x, y) = tokio::join!(record_detected(&pool, "ALPACA-T", "ALPACA", &a), record_detected(&pool, "ALPACA-T", "ALPACA", &b));
            x.unwrap();
            y.unwrap();
            let levels: Vec<String> = rows(&pool, "ALPACA-T").await.into_iter().map(|r| r.2).collect();
            assert!(levels == ["other_market", "other_market"] || levels == ["realtime", "realtime"], "{levels:?}");
        }
    }

    /// A manual plan's age is when it was set, not when it was read.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn manual_plan_age_is_when_it_was_set() {
        let pool = migrated_db().await;
        connection(&pool, "ALPACA-T", "ALPACA", "PAPER").await;
        sqlx::query("UPDATE broker_connection SET data_plan = 'basic', data_plan_set_at = now() - interval '10 minutes' WHERE code = 'ALPACA-T'")
            .execute(&pool)
            .await
            .unwrap();
        let e = entitlement(&pool, "ALPACA", "XNAS").await.unwrap().unwrap();
        let age = Utc::now() - e.at;
        assert!(age > chrono::Duration::minutes(9) && age < chrono::Duration::minutes(11), "{age}");
    }

    /// Ruling A, then the connection appears: the skipped key is forgotten,
    /// so the feed's next report of the same level is written.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn skipped_observation_re_reports_once_the_connection_exists() {
        let pool = migrated_db().await;
        let reg = gateway::md::plans::Observations::default();
        assert!(reg.report(obs("IBKR_TWS-PAPER", "XNAS", Level::Delayed)));
        flush(&pool, &reg, reg.drain()).await;
        assert!(rows(&pool, "IBKR_TWS-PAPER").await.is_empty());
        connection(&pool, "IBKR_TWS-PAPER", "IBKR_TWS", "PAPER").await;
        assert!(reg.report(obs("IBKR_TWS-PAPER", "XNAS", Level::Delayed)), "the same level counts as a change again");
        flush(&pool, &reg, reg.drain()).await;
        assert_eq!(rows(&pool, "IBKR_TWS-PAPER").await.len(), 1);
    }

    /// Clearing a connection's credential drops what detection said, not what a feed saw.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn clearing_detected_keeps_observed() {
        let pool = migrated_db().await;
        connection(&pool, "ALPACA-T", "ALPACA", "PAPER").await;
        let d = Detected { plan: Some("basic"), grants: vec![("XNAS".into(), Level::OtherMarket)], reason: "refused".into() };
        record_detected(&pool, "ALPACA-T", "ALPACA", &d).await.unwrap();
        let o = Observation { connection: "ALPACA-T".into(), product: "ALPACA", venue: "XNYS".into(), level: Level::Delayed, reason: "seen".into(), at: Utc::now() };
        assert!(record_observed(&pool, &o).await.unwrap());
        clear_detected(&pool, "ALPACA-T").await.unwrap();
        assert_eq!(rows(&pool, "ALPACA-T").await, [("ALPACA".into(), "XNYS".into(), "delayed".into(), "observed".into())]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn detect_all_returns_counts() {
        let pool = migrated_db().await;
        let state = crate::handlers::tests::test_app_state(pool.clone());
        // No auto connection: nothing detected, nothing failed.
        assert_eq!(detect_all(&state, None).await, (0, 0));
        // An auto connection with no stored credential is skipped, not counted.
        connection(&pool, "ALPACA-T", "ALPACA", "PAPER").await;
        sqlx::query("UPDATE broker_connection SET data_plan = 'auto' WHERE code = 'ALPACA-T'").execute(&pool).await.unwrap();
        assert_eq!(detect_all(&state, None).await, (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn manual_setting_resolves_without_evidence() {
        let pool = migrated_db().await;
        connection(&pool, "ALPACA-T", "ALPACA", "PAPER").await;
        assert_eq!(entitlement(&pool, "ALPACA", "XNAS").await.unwrap(), None);
        sqlx::query("UPDATE broker_connection SET data_plan = 'algo_trader_plus' WHERE code = 'ALPACA-T'").execute(&pool).await.unwrap();
        let e = entitlement(&pool, "ALPACA", "XNAS").await.unwrap().unwrap();
        assert_eq!((e.level, e.source), (Level::Realtime, Source::Manual));
    }
}
