//! Stored passes of recurring loops (`job_run`). Bounded: 200 rows per job.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use super::registry::{self, JobSpec, Pass, Run, Schedule};
use super::schedule::{at, daily, Outcome, Retry};

pub const KEEP_PER_JOB: i64 = 200;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StoredRun {
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub status: String,
    pub note: String,
    pub skipped_passes: i32,
}

impl StoredRun {
    pub fn duration_ms(&self) -> i64 {
        (self.finished_at - self.started_at).num_milliseconds().max(0)
    }
}

pub async fn insert(pool: &PgPool, job: &str, run: &Run) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO job_run (job, started_at, finished_at, status, note, skipped_passes) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(job)
    .bind(run.started_at)
    .bind(run.finished_at)
    .bind(run.status.as_str())
    .bind(&run.note)
    .bind(run.skipped_passes)
    .execute(pool)
    .await
    .map(|_| ())
}

/// The newest row of each job.
pub async fn last_per_job(pool: &PgPool) -> Result<HashMap<String, StoredRun>, sqlx::Error> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT DISTINCT ON (job) job, started_at, finished_at, status, note, skipped_passes \
         FROM job_run ORDER BY job, started_at DESC, id DESC",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("job")?,
                StoredRun {
                    started_at: r.try_get("started_at")?,
                    finished_at: r.try_get("finished_at")?,
                    status: r.try_get("status")?,
                    note: r.try_get("note")?,
                    skipped_passes: r.try_get("skipped_passes")?,
                },
            ))
        })
        .collect()
}

/// Newest first. `limit` is cut to 1..=200.
pub async fn runs(pool: &PgPool, job: &str, limit: i64) -> Result<Vec<StoredRun>, sqlx::Error> {
    sqlx::query_as::<_, StoredRun>(
        "SELECT started_at, finished_at, status, note, skipped_passes FROM job_run \
         WHERE job = $1 ORDER BY started_at DESC, id DESC LIMIT $2",
    )
    .bind(job)
    .bind(limit.clamp(1, KEEP_PER_JOB))
    .fetch_all(pool)
    .await
}

/// Deletes every row past the newest `KEEP_PER_JOB` of its job.
pub async fn prune(pool: &PgPool) -> Result<u64, sqlx::Error> {
    sqlx::query(&prune_sql(""))
        .bind(KEEP_PER_JOB)
        .execute(pool)
        .await
        .map(|r| r.rows_affected())
}

/// UTC time of day the prune runs.
const RUN_AT: (u32, u32) = (3, 30);

pub(crate) const JOB: JobSpec = JobSpec {
    name: "job_run_prune",
    title: "Job run cleanup",
    description: "Deletes job runs past the newest 200 of each job.",
    schedule: Schedule::Daily { hour: RUN_AT.0, minute: RUN_AT.1 },
};

async fn prune_pass(pool: &PgPool) -> Pass {
    match prune(pool).await {
        Ok(n) => Pass::done(format!("{n} rows deleted")),
        Err(e) => {
            tracing::warn!(error = %e, "job run prune failed");
            Pass::failed(e.to_string())
        }
    }
}

/// Background task: prune daily at 03:30 UTC, forever.
pub async fn run_prune(pool: PgPool) {
    registry::register(&JOB);
    daily("job run prune", at(RUN_AT.0, RUN_AT.1), Retry::NONE, |_| async {
        registry::run(JOB.name, || prune_pass(&pool)).await;
        Outcome::Done
    })
    .await;
}

/// `filter` limits which rows are ranked; it is empty in production.
fn prune_sql(filter: &str) -> String {
    format!(
        "DELETE FROM job_run WHERE id IN (\
           SELECT id FROM (\
             SELECT id, row_number() OVER (PARTITION BY job ORDER BY started_at DESC, id DESC) AS n \
             FROM job_run {filter}) ranked \
           WHERE n > $1)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::registry::{self, RunStatus};
    use chrono::Duration;

    /// Like `prune`, for the named jobs only, so tests do not touch other rows.
    async fn prune_only(pool: &PgPool, jobs: &[&str]) -> Result<u64, sqlx::Error> {
        let jobs: Vec<String> = jobs.iter().map(|j| j.to_string()).collect();
        sqlx::query(&prune_sql("WHERE job = ANY($2)"))
            .bind(KEEP_PER_JOB)
            .bind(jobs)
            .execute(pool)
            .await
            .map(|r| r.rows_affected())
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn run_prune_job_deletes_old_rows() {
        let _lock = PRUNING.lock().await;
        let pool = pool().await;
        let job = job_name();
        for i in 0..205 {
            insert(&pool, &job, &run_at(1000 - i, &i.to_string())).await.unwrap();
        }
        // The prune is global: other rows may go too, so the count is a lower bound.
        let Pass::Done(note) = prune_pass(&pool).await else { panic!("expected a done pass") };
        assert!(note.ends_with(" rows deleted"), "{note}");
        assert_eq!(runs(&pool, &job, 9999).await.unwrap().len(), 200);
        cleanup(&pool, &[&job]).await;
    }

    /// `prune` ranks every job, so the tests that prune must not overlap.
    static PRUNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn pool() -> PgPool {
        crate::strategies::test_support::dev_pool().await
    }

    fn job_name() -> String {
        format!("test-{}", uuid::Uuid::new_v4())
    }

    fn run_at(offset_secs: i64, note: &str) -> Run {
        let started_at = Utc::now() - Duration::seconds(offset_secs);
        Run {
            started_at,
            finished_at: started_at + Duration::milliseconds(1500),
            status: RunStatus::Ok,
            note: note.to_string(),
            skipped_passes: 0,
        }
    }

    async fn cleanup(pool: &PgPool, jobs: &[&str]) {
        for j in jobs {
            sqlx::query("DELETE FROM job_run WHERE job = $1").bind(j).execute(pool).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn insert_and_read_back() {
        let pool = pool().await;
        let job = job_name();
        let mut run = run_at(10, "did a thing");
        run.status = RunStatus::Failed;
        run.skipped_passes = 7;
        insert(&pool, &job, &run).await.unwrap();
        let got = runs(&pool, &job, 10).await.unwrap();
        assert_eq!(got.len(), 1);
        let g = &got[0];
        assert_eq!(g.started_at.timestamp_micros(), run.started_at.timestamp_micros());
        assert_eq!(g.finished_at.timestamp_micros(), run.finished_at.timestamp_micros());
        assert_eq!((g.status.as_str(), g.note.as_str(), g.skipped_passes), ("failed", "did a thing", 7));
        assert_eq!(g.duration_ms(), 1500);
        cleanup(&pool, &[&job]).await;
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn last_per_job_returns_the_newest_row_of_each() {
        let pool = pool().await;
        let (a, b) = (job_name(), job_name());
        insert(&pool, &a, &run_at(30, "old")).await.unwrap();
        insert(&pool, &a, &run_at(10, "new")).await.unwrap();
        insert(&pool, &b, &run_at(20, "only")).await.unwrap();
        let last = last_per_job(&pool).await.unwrap();
        assert_eq!(last[&a].note, "new");
        assert_eq!(last[&b].note, "only");
        cleanup(&pool, &[&a, &b]).await;
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn runs_are_newest_first_and_capped() {
        let pool = pool().await;
        let job = job_name();
        for i in 0..205 {
            insert(&pool, &job, &run_at(1000 - i, &i.to_string())).await.unwrap();
        }
        let two = runs(&pool, &job, 2).await.unwrap();
        assert_eq!((two[0].note.as_str(), two[1].note.as_str()), ("204", "203"));
        assert_eq!(runs(&pool, &job, 0).await.unwrap().len(), 1);
        assert_eq!(runs(&pool, &job, 9999).await.unwrap().len(), 200);
        cleanup(&pool, &[&job]).await;
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn prune_keeps_the_newest_200_of_each_job() {
        let _lock = PRUNING.lock().await;
        let pool = pool().await;
        let (a, b) = (job_name(), job_name());
        for i in 0..250 {
            insert(&pool, &a, &run_at(1000 - i, &i.to_string())).await.unwrap();
        }
        for i in 0..10 {
            insert(&pool, &b, &run_at(1000 - i, &i.to_string())).await.unwrap();
        }
        assert_eq!(prune_only(&pool, &[&a, &b]).await.unwrap(), 50);
        let kept: Vec<i32> = sqlx::query_scalar::<_, String>(
            "SELECT note FROM job_run WHERE job = $1 ORDER BY started_at",
        )
        .bind(&a)
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|n| n.parse().unwrap())
        .collect();
        assert_eq!(kept, (50..250).collect::<Vec<_>>());
        assert_eq!(runs(&pool, &b, 200).await.unwrap().len(), 10);
        cleanup(&pool, &[&a, &b]).await;
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn check_refuses_a_long_note_and_a_bad_status() {
        let pool = pool().await;
        let job = job_name();
        let sql = "INSERT INTO job_run (job, started_at, finished_at, status, note) VALUES ($1, now(), now(), $2, $3)";
        let long = "x".repeat(201);
        assert!(sqlx::query(sql).bind(&job).bind("ok").bind(&long).execute(&pool).await.is_err());
        assert!(sqlx::query(sql).bind(&job).bind("running").bind("").execute(&pool).await.is_err());
        assert!(sqlx::query(sql).bind(&job).bind("ok").bind("x".repeat(200)).execute(&pool).await.is_ok());
        cleanup(&pool, &[&job]).await;
    }

    #[tokio::test]
    async fn a_dead_database_does_not_stop_the_writer() {
        // A lazy pool to a closed port: every insert fails.
        let dead = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://u:p@127.0.0.1:1/x")
            .unwrap();
        let (tx, handle) = registry::spawn_writer(dead);
        for i in 0..3 {
            // The sender never waits for the writer.
            tx.try_send((format!("dead-{i}"), run_at(0, ""))).unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!handle.is_finished());
        assert!(tx.try_send(("dead-3".into(), run_at(0, ""))).is_ok());
    }
}
