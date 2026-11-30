//! The migration runner — the port of `db/scripts/migrate.sh`.
//!
//! Semantics are deliberately identical to the script's, because an existing
//! database must see no change: same tracking table, same two targets, same
//! per-file transaction. The 43 rows already in `public._mdm_migrations` are
//! honoured, so `migrate` on the current dev database applies nothing.
//!
//! `\i` becomes reading an embedded file, and `SET ROLE` is plain SQL that sqlx's
//! simple query protocol runs happily alongside the rest of the file — which is
//! what makes psql unnecessary.

use std::collections::HashSet;

use sqlx::PgPool;

use super::assets::{self, MigrationTarget, TARGETS};

/// A migration that has not been applied to its target yet.
#[derive(Debug)]
pub struct Pending {
    pub schema: &'static str,
    pub filename: String,
}

/// Create each schema and the shared tracking table.
///
/// `AUTHORIZATION` names the one role, so every object a migration creates ends up
/// owned by it.
pub async fn ensure_tracking(pool: &PgPool) -> Result<(), sqlx::Error> {
    for t in &TARGETS {
        sqlx::raw_sql(&format!(
            "CREATE SCHEMA IF NOT EXISTS {} AUTHORIZATION {};",
            t.schema,
            super::provision::ROLE
        ))
        .execute(pool)
        .await?;
    }
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS public._mdm_migrations (
             target     text NOT NULL,
             filename   text NOT NULL,
             applied_at timestamptz NOT NULL DEFAULT now(),
             PRIMARY KEY (target, filename)
         );",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the tracking table exists, without creating it. `status` uses this —
/// unlike `init`/`migrate`, a read-only inspection must never issue `CREATE
/// SCHEMA`/`CREATE TABLE`.
pub async fn is_migrated(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let found: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public._mdm_migrations')::text")
            .fetch_one(pool)
            .await?;
    Ok(found.is_some())
}

/// Every filename already recorded for one target, as a set.
///
/// Fetched once per target rather than asked per file: there are 40-odd embedded
/// migrations, and the common case (`migrate` or `status` on an up-to-date
/// database) answered "already applied" for every one of them, which cost one
/// round-trip each.
async fn applied_set(pool: &PgPool, schema: &str) -> Result<HashSet<String>, sqlx::Error> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT filename FROM public._mdm_migrations WHERE target = $1")
            .bind(schema)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Everything not yet applied, in apply order.
pub async fn pending(pool: &PgPool) -> Result<Vec<Pending>, sqlx::Error> {
    let mut out = Vec::new();
    for t in &TARGETS {
        let applied = applied_set(pool, t.schema).await?;
        for (filename, _) in assets::migrations(t) {
            if !applied.contains(&filename) {
                out.push(Pending { schema: t.schema, filename });
            }
        }
    }
    Ok(out)
}

/// How many migrations this database has recorded.
pub async fn applied_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM public._mdm_migrations")
        .fetch_one(pool)
        .await
}

/// Env override for the OIDC issuer used to backfill `principal_identity`
/// (migration 0047). Wins over `[auth.oidc].issuer`.
pub const BACKFILL_ISSUER_ENV: &str = "OMS_OIDC_ISSUER_FOR_BACKFILL";

/// The issuer migration 0047 links existing `external_subject`s under:
/// `OMS_OIDC_ISSUER_FOR_BACKFILL`, else `[auth.oidc].issuer`, else none (the
/// subjects are then left unlinked and their owners re-link via invite).
fn backfill_issuer() -> Option<String> {
    std::env::var(BACKFILL_ISSUER_ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| crate::config::load().and_then(|c| c.auth.oidc.issuer.clone()))
}

/// Apply every pending migration. Returns how many ran.
pub async fn apply_all(pool: &PgPool) -> Result<u64, sqlx::Error> {
    apply_matching(pool, |_, _| true).await
}

/// Apply the pending migrations `include(schema, filename)` accepts, in apply
/// order. Tests use this to stop short of a migration and seed pre-migration data.
pub(crate) async fn apply_matching(
    pool: &PgPool,
    include: impl Fn(&str, &str) -> bool,
) -> Result<u64, sqlx::Error> {
    let issuer = backfill_issuer();
    let mut applied = 0;
    for t in &TARGETS {
        let already = applied_set(pool, t.schema).await?;
        for (filename, sql) in assets::migrations(t) {
            if already.contains(&filename) || !include(t.schema, &filename) {
                continue;
            }
            apply_one(pool, t, &filename, sql, issuer.as_deref()).await?;
            applied += 1;
        }
    }
    Ok(applied)
}

/// One migration, one transaction: become the owner, set the search path, run the
/// file, then record it. Recording inside the same transaction is what makes a
/// failed migration leave no trace.
async fn apply_one(
    pool: &PgPool,
    target: &MigrationTarget,
    filename: &str,
    sql: &str,
    backfill_issuer: Option<&str>,
) -> Result<(), sqlx::Error> {
    tracing::info!("[{}] applying {}", target.schema, filename);
    let mut tx = pool.begin().await?;

    sqlx::raw_sql(&format!(
        "SET ROLE {}; SET search_path TO {};",
        super::provision::ROLE,
        target.schema
    ))
    .execute(&mut *tx)
    .await?;

    // Transaction-local, so it is visible to this file only and never leaks
    // back into the pool's connection.
    sqlx::query("SELECT set_config('oms.backfill_issuer', $1, true)")
        .bind(backfill_issuer.unwrap_or(""))
        .execute(&mut *tx)
        .await?;

    sqlx::raw_sql(sql).execute(&mut *tx).await?;

    // Back to the connecting role before writing the tracking row — the table is
    // owned by the admin, not by the migration's owner role.
    sqlx::raw_sql("RESET ROLE;").execute(&mut *tx).await?;
    sqlx::query("INSERT INTO public._mdm_migrations (target, filename) VALUES ($1, $2)")
        .bind(target.schema)
        .bind(filename)
        .execute(&mut *tx)
        .await?;

    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::database::config;

    /// Full round trip against a real server: applying twice must be a no-op the
    /// second time, regardless of how much was already applied before this test ran
    /// (a fresh database, one already fully migrated by `oms database init`, or
    /// anything in between). Idempotency is the whole contract of `migrate` — the
    /// exact migration count is pinned separately by `embeds_every_migration` in
    /// `assets.rs` — and idempotency cannot be tested without Postgres.
    ///
    /// Run with: cargo test -- --ignored
    /// Requires: a live Postgres reachable via the usual POSTGRES_* config.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn applying_twice_is_a_no_op() {
        let cfg = config::resolve(config::PostgresOverrides::default());
        let pool = sqlx::PgPool::connect(&cfg.url()).await.expect("connect");

        ensure_tracking(&pool).await.expect("tracking table");
        apply_all(&pool).await.expect("first apply");
        let second = apply_all(&pool).await.expect("second apply");

        assert_eq!(second, 0, "second run applied {second} migrations; expected 0");
        assert!(pending(&pool).await.expect("pending").is_empty());
    }

    /// Per-venue sources, daily closes, the calendar open time and the European
    /// calendars (oms 0081, public 0030–0031).
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn venue_sources_and_closes_exist() {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("connect isolated test database");

        sqlx::query("DELETE FROM venue_source WHERE venue = 'TESTV'").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO venue_source (venue, product, rank) VALUES ('TESTV', 'ibkr_tws', 1)")
            .execute(&pool)
            .await
            .unwrap();
        let enabled: bool = sqlx::query_scalar("SELECT enabled FROM venue_source WHERE venue = 'TESTV' AND product = 'ibkr_tws'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(enabled, "enabled defaults to true");
        sqlx::query("DELETE FROM venue_source WHERE venue = 'TESTV'").execute(&pool).await.unwrap();

        sqlx::query("DELETE FROM instrument WHERE symbol = 'CLOSETEST'").execute(&pool).await.unwrap();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, contract_size, price_precision, price_increment) \
             VALUES ('CLOSETEST', 'XCME', 'CLOSETEST', 'INDEX', 'FUTURE', 'USD', 'ACTIVE', 50, 2, 0.25) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        for (day, kind) in [(1, "settlement"), (2, "official_close"), (3, "utc_close")] {
            sqlx::query(
                "INSERT INTO daily_close (instrument_id, session_date, price, kind, source) \
                 VALUES ($1, make_date(2026, 11, $2), 100.5, $3, 'test')",
            )
            .bind(id)
            .bind(day)
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("kind {kind} should be accepted: {e}"));
        }
        let bad = sqlx::query(
            "INSERT INTO daily_close (instrument_id, session_date, price, kind, source) \
             VALUES ($1, make_date(2026, 11, 4), 1, 'bogus', 'test')",
        )
        .bind(id)
        .execute(&pool)
        .await;
        assert!(bad.is_err(), "a bad kind must be rejected");
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();

        let gone: Option<String> = sqlx::query_scalar("SELECT to_regclass('oms.provider_feed_policy')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(gone.is_none(), "provider_feed_policy must be dropped");

        let open: Option<chrono::NaiveTime> = sqlx::query_scalar("SELECT open_time FROM public.calendar WHERE code = 'XCME'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(open, chrono::NaiveTime::from_hms_opt(17, 0, 0));

        let orphans: Vec<String> = sqlx::query_scalar("SELECT code FROM public.calendar WHERE close_time IS NOT NULL AND open_time IS NULL")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(orphans.is_empty(), "calendars with a close but no open: {orphans:?}");

        // European venues IBKR relays have their own hours, not 24/7
        let eu: Vec<(String, String, Option<chrono::NaiveTime>, Option<chrono::NaiveTime>)> = sqlx::query_as(
            "SELECT code, timezone, open_time, close_time FROM public.calendar WHERE code IN ('XETR', 'XEUR', 'XSWX', 'XLON') ORDER BY code",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let t = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0);
        assert_eq!(
            eu,
            vec![
                ("XETR".to_string(), "Europe/Berlin".to_string(), t(9, 0), t(17, 30)),
                ("XEUR".to_string(), "Europe/Berlin".to_string(), t(8, 0), t(22, 0)),
                ("XLON".to_string(), "Europe/London".to_string(), t(8, 0), t(16, 30)),
                ("XSWX".to_string(), "Europe/Zurich".to_string(), t(9, 0), t(17, 30)),
            ]
        );
    }
}
