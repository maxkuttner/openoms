//! End-of-day sweep: once a day, pull each reconciled connection's executions
//! back over its `eod_lookback` and book what the intraday pulls missed.
//!
//! The sweep never moves the intraday cursors (see `ReconcilerHandle::sweep`).
//! Each run is recorded as a `system` job of kind `eod_sweep`, subject the
//! connection, its [`SweepReport`] as the result.
//! A connection that is not ready (no live reconciler, or its venue is down)
//! is tried again later, see [`RETRY`].

use std::str::FromStr;
use std::sync::Mutex;

use chrono::Duration;
use sqlx::PgPool;
use tracing::{error, info, warn};

use super::schedule::{at, daily, with_retry, Outcome, Retry};
use super::registry::{self, JobSpec, Pass, Schedule};
use super::{record_outcome, JobKind};
use crate::reconciler::SweepReport;

/// UTC time of day the sweep runs.
const RUN_AT: (u32, u32) = (0, 15);

/// A venue that is down at sweep time (an IBKR nightly restart, for example)
/// gets a new try every 10 minutes for up to 2 hours.
const RETRY: Retry = Retry::minutes(10, 120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookback {
    D1,
    W1,
    M1,
    Y1,
    Y5,
    Y10,
}

impl Lookback {
    pub fn duration(&self) -> Duration {
        Duration::days(match self {
            Self::D1 => 1,
            Self::W1 => 7,
            Self::M1 => 30,
            Self::Y1 => 365,
            Self::Y5 => 5 * 365,
            Self::Y10 => 10 * 365,
        })
    }
}

impl FromStr for Lookback {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "1d" => Self::D1,
            "1w" => Self::W1,
            "1m" => Self::M1,
            "1y" => Self::Y1,
            "5y" => Self::Y5,
            "10y" => Self::Y10,
            other => return Err(format!("unknown lookback {other:?}; one of 1d, 1w, 1m, 1y, 5y, 10y")),
        })
    }
}

/// Sweep one connection now and record the job. `None` when it has no live reconciler.
pub async fn run_connection(pool: &PgPool, connection: &str, lookback: Lookback) -> Option<SweepReport> {
    let report = sweep(connection, lookback).await?;
    record(pool, connection, &report).await;
    Some(report)
}

/// Sweep one connection. `None` when it has no live reconciler.
async fn sweep(connection: &str, lookback: Lookback) -> Option<SweepReport> {
    let handles = crate::reconciler::live_all(connection);
    let mut report: Option<SweepReport> = None;
    for handle in handles {
        let one = handle.sweep(lookback.duration()).await;
        drop(handle);
        report = Some(match report {
            None => one,
            Some(sum) => sum.merge(one),
        });
    }
    let report = report?;
    info!(connection, ?report, "eod sweep");
    Some(report)
}

/// Record a sweep as a `system` job: failed when [`failure`] says so.
async fn record(pool: &PgPool, connection: &str, report: &SweepReport) {
    match serde_json::to_value(report) {
        Ok(result) => {
            let error = failure(report);
            if let Some(err) = &error {
                warn!(connection, error = %err, "eod sweep failed");
            }
            if let Err(e) = record_outcome(pool, JobKind::EodSweep, Some(connection), "system", result, error.as_deref()).await {
                error!(connection, error = %e, "could not record the eod sweep as a job");
            }
        }
        Err(e) => error!(connection, error = %e, "eod sweep report not serializable"),
    }
}

/// One scheduled attempt for one connection.
/// The venue is not ready when it has no live reconciler, or when it was
/// unreachable and nothing was booked. Then the attempt records nothing,
/// unless it is the last one.
async fn attempt(pool: &PgPool, connection: &str, lookback: Lookback, last: bool, result: &Mutex<Conn>) -> Outcome {
    let Some(report) = sweep(connection, lookback).await else {
        return if last { Outcome::Done } else { Outcome::NotReady("no live reconciler".into()) };
    };
    if !last && venue_was_down(&report) {
        return Outcome::NotReady(report.errors.join("; "));
    }
    *result.lock().unwrap_or_else(|e| e.into_inner()) = failure(&report).map_or(Conn::Swept, Conn::Failed);
    record(pool, connection, &report).await;
    Outcome::Done
}

/// The venue was unreachable and the sweep did nothing, so a later try may do better.
fn venue_was_down(report: &SweepReport) -> bool {
    report.venue_down && report.booked == 0 && report.failed == 0
}

/// A sweep that booked nothing and hit failures or errors failed; its error is
/// every error text (the report keeps them too). One that booked something
/// succeeded, with its errors in the report.
pub(crate) fn failure(report: &SweepReport) -> Option<String> {
    if report.booked > 0 || (report.failed == 0 && report.errors.is_empty()) {
        return None;
    }
    Some(if report.errors.is_empty() {
        format!("{} fills failed to ingest", report.failed)
    } else {
        report.errors.join("; ")
    })
}

/// How one connection ended. It stays `NoReconciler` when no attempt had a report.
enum Conn {
    NoReconciler,
    Swept,
    Failed(String),
}

/// What one daily sweep did: connections swept, connections with no live
/// reconciler, and the failure text of each connection whose last attempt failed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepSummary {
    pub connections: usize,
    pub skipped: usize,
    pub failed: Vec<String>,
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "eod_sweep",
    title: "End-of-day executions",
    description: "Pulls missed executions of each connection and books them.",
    schedule: Schedule::Daily { hour: RUN_AT.0, minute: RUN_AT.1 },
};

fn pass_of(s: &SweepSummary) -> Pass {
    let mut note = format!("{} connections swept", s.connections);
    if s.skipped > 0 {
        note.push_str(&format!(", {} skipped (no live reconciler)", s.skipped));
    }
    match s.failed.first() {
        None => Pass::done(note),
        Some(first) => Pass::failed(format!("{note}, {} failed: {first}", s.failed.len())),
    }
}

/// Sweep every active connection. Each connection retries on its own,
/// so one venue that is down does not delay the others.
pub(crate) async fn run_once(pool: &PgPool, retry: Retry) -> SweepSummary {
    let rows: Vec<(String, String)> = match sqlx::query_as("SELECT code, eod_lookback FROM broker_connection WHERE status = 'ACTIVE' ORDER BY code")
        .fetch_all(pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            error!(error = %e, "eod sweep: connections unreadable");
            return SweepSummary { failed: vec![format!("connections unreadable: {e}")], ..Default::default() };
        }
    };
    let mut sweeps = Vec::new();
    for (code, lookback) in rows {
        match lookback.parse::<Lookback>() {
            Ok(lookback) => sweeps.push(async move {
                let result = Mutex::new(Conn::NoReconciler);
                with_retry("eod sweep", retry, |a| attempt(pool, &code, lookback, a.last, &result)).await;
                match result.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    Conn::Failed(e) => Conn::Failed(format!("{code}: {e}")),
                    other => other,
                }
            }),
            Err(e) => warn!(connection = %code, error = %e, "eod sweep skipped"),
        }
    }
    let results = futures_util::future::join_all(sweeps).await;
    let mut summary = SweepSummary::default();
    for r in results {
        match r {
            Conn::NoReconciler => summary.skipped += 1,
            Conn::Swept => summary.connections += 1,
            Conn::Failed(e) => {
                summary.connections += 1;
                summary.failed.push(e);
            }
        }
    }
    summary
}

/// Background task: sweep daily at 00:15 UTC, forever.
pub async fn run(pool: PgPool) {
    registry::register(&JOB);
    daily("eod sweep", at(RUN_AT.0, RUN_AT.1), Retry::NONE, |_| async {
        registry::run(JOB.name, || async { pass_of(&run_once(&pool, RETRY).await) }).await;
        Outcome::Done
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn eod_sweep_lookback_parses_all_six_values() {
        let want = [("1d", 1), ("1w", 7), ("1m", 30), ("1y", 365), ("5y", 5 * 365), ("10y", 10 * 365)];
        for (s, days) in want {
            assert_eq!(s.parse::<Lookback>().unwrap().duration(), chrono::Duration::days(days), "{s}");
        }
        assert!("2w".parse::<Lookback>().is_err());
        assert!("".parse::<Lookback>().is_err());
    }

    #[test]
    fn eod_summary_failed_connection_makes_a_failed_pass() {
        let ok = SweepSummary { connections: 3, ..Default::default() };
        assert_eq!(pass_of(&ok), Pass::done("3 connections swept"));
        let skipped = SweepSummary { connections: 2, skipped: 1, ..Default::default() };
        assert_eq!(pass_of(&skipped), Pass::done("2 connections swept, 1 skipped (no live reconciler)"));
        let bad = SweepSummary { connections: 3, skipped: 0, failed: vec!["IBKR: venue down".into(), "BINANCE: x".into()] };
        assert_eq!(pass_of(&bad), Pass::failed("3 connections swept, 2 failed: IBKR: venue down"));
    }

    #[test]
    fn a_sweep_with_only_failures_is_a_failed_job_with_its_errors() {
        let at = Utc.with_ymd_and_hms(2026, 11, 18, 0, 15, 0).unwrap();
        let mut r = SweepReport { requested_from: at, obtained_from: at, booked: 0, duplicates: 3, breaks: 0, failed: 1, errors: vec!["a BTCUSDT: fill x: boom".into()], venue_down: false };
        assert_eq!(failure(&r).as_deref(), Some("a BTCUSDT: fill x: boom"));
        r.errors.clear();
        assert_eq!(failure(&r).as_deref(), Some("1 fills failed to ingest"));
        r.booked = 1;
        assert_eq!(failure(&r), None, "booked something: succeeded");
        r = SweepReport { booked: 0, failed: 0, errors: vec!["a: scopes: down".into()], ..r };
        assert!(failure(&r).is_some(), "a venue error with nothing booked fails");
        r.errors.clear();
        assert_eq!(failure(&r), None, "a clean empty sweep succeeds");
    }

    #[test]
    fn only_an_unreachable_venue_with_nothing_done_is_retried() {
        let at = Utc.with_ymd_and_hms(2026, 12, 4, 0, 15, 0).unwrap();
        let mut r = SweepReport { requested_from: at, obtained_from: at, booked: 0, duplicates: 0, breaks: 0, failed: 0, errors: vec!["0 : network error: IBKR gateway reconnecting; retry".into()], venue_down: true };
        assert!(venue_was_down(&r));
        r.booked = 1;
        assert!(!venue_was_down(&r), "booked something: record it");
        r.booked = 0;
        r.failed = 1;
        assert!(!venue_was_down(&r), "a booking error is not a venue outage");
        r.failed = 0;
        r.venue_down = false;
        assert!(!venue_was_down(&r), "a refusal is not retried");
    }
}
