//! The TCA sweep: measure each finished order once, three minutes after its last fill.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tracing::{error, info};
use uuid::Uuid;

use super::store;
use crate::app_state::AppState;
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};

const TICK: Duration = Duration::from_secs(60);
const BATCH: i64 = 200;

/// Measure the orders that are due. Returns how many rows were stored.
pub async fn run_once(pool: &PgPool, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
    run_only(pool, now, None).await
}

/// As `run_once`, for the given orders only (tests).
pub async fn run_only(pool: &PgPool, now: DateTime<Utc>, only: Option<&[Uuid]>) -> Result<usize, sqlx::Error> {
    let mut stored = 0;
    for order_id in store::due(pool, now, BATCH, only).await? {
        // One failed order does not stop the others.
        match store::compute_one(pool, order_id, now).await {
            Ok(true) => stored += 1,
            Ok(false) => {}
            Err(e) => error!(%order_id, error = %e, "tca: order not measured"),
        }
    }
    Ok(stored)
}

/// Run for good. A panic ends the task, so restart it after a short wait.
pub fn supervise(state: AppState) {
    tokio::spawn(async move {
        loop {
            match tokio::spawn(run(state.clone())).await {
                Ok(()) => return,
                Err(e) => {
                    error!(error = %e, "tca sweep stopped; restarting in 60 s");
                    registry::panicked(JOB.name, &e.to_string());
                }
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "tca_sweep",
    title: "Execution quality",
    description: "Measures the execution cost of finished orders.",
    schedule: Schedule::Every(TICK),
};

fn pass_of(result: Result<usize, String>) -> Pass {
    match result {
        Ok(0) => Pass::Idle,
        Ok(n) => Pass::done(format!("{n} orders measured")),
        Err(e) => Pass::failed(e),
    }
}

/// Sweep at once (a restart must not wait), then every minute.
async fn run(state: AppState) {
    registry::register(&JOB);
    loop {
        registry::run(JOB.name, || async {
            let result = run_once(state.pool(), Utc::now()).await;
            match &result {
                Ok(0) => {}
                Ok(n) => info!(orders = n, "tca sweep"),
                Err(e) => error!(error = %e, "tca sweep failed"),
            }
            pass_of(result.map_err(|e| e.to_string()))
        })
        .await;
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod pass_tests {
    use super::*;

    #[test]
    fn tca_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok(0)), Pass::Idle);
        assert_eq!(pass_of(Ok(3)), Pass::Done("3 orders measured".into()));
        assert_eq!(pass_of(Err("db down".to_string())), Pass::Failed("db down".into()));
    }
}
