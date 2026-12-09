//! Daily background tasks, with retry.
//!
//! `daily` runs a task once a day at a fixed UTC time.
//! A task returns `Outcome::NotReady` when it cannot run yet, for example
//! because a venue is reconnecting. `with_retry` then tries it again later.

use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, NaiveTime, Utc};
use tracing::info;

/// The result of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The task could not run now. The text says why.
    NotReady(String),
}

/// How often to try again after `NotReady`, and for how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    pub every: Duration,
    pub for_at_most: Duration,
}

impl Retry {
    /// Try once only.
    pub const NONE: Retry = Retry { every: Duration::ZERO, for_at_most: Duration::ZERO };

    pub const fn minutes(every: u64, for_at_most: u64) -> Retry {
        Retry { every: Duration::from_secs(every * 60), for_at_most: Duration::from_secs(for_at_most * 60) }
    }
}

/// One attempt. `last` is true when no retry follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    pub number: u32,
    pub last: bool,
}

/// The next `at` (UTC) strictly after `now`.
pub fn next_run(now: DateTime<Utc>, at: NaiveTime) -> DateTime<Utc> {
    let today = now.date_naive().and_time(at).and_utc();
    if today > now { today } else { today + chrono::Duration::days(1) }
}

/// The latest `at` (UTC) at or before `now`.
pub fn prev_run(now: DateTime<Utc>, at: NaiveTime) -> DateTime<Utc> {
    let today = now.date_naive().and_time(at).and_utc();
    if today <= now { today } else { today - chrono::Duration::days(1) }
}

/// Run `task` until it returns `Done` or the retry time is over.
/// Returns the outcome of the final attempt.
pub async fn with_retry<F, Fut>(name: &str, retry: Retry, mut task: F) -> Outcome
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Outcome>,
{
    let start = tokio::time::Instant::now();
    let mut number = 1;
    loop {
        let last = start.elapsed() + retry.every >= retry.for_at_most;
        match task(Attempt { number, last }).await {
            Outcome::NotReady(why) if !last => {
                info!(task = name, attempt = number, reason = %why, "not ready; trying again later");
                tokio::time::sleep(retry.every).await;
                number += 1;
            }
            outcome => return outcome,
        }
    }
}

/// Run `task` every day at `at` (UTC), forever.
pub async fn daily<F, Fut>(name: &str, at: NaiveTime, retry: Retry, mut task: F)
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Outcome>,
{
    loop {
        let wait = (next_run(Utc::now(), at) - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(wait).await;
        with_retry(name, retry, &mut task).await;
    }
}

/// `hh:mm` as a `NaiveTime`. Panics on an invalid time, so use constants only.
pub fn at(hour: u32, minute: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, minute, 0).expect("valid time of day")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn next_run_is_today_or_tomorrow() {
        assert_eq!(next_run(utc("2026-12-03T00:14:00Z"), at(0, 15)), utc("2026-12-03T00:15:00Z"));
        assert_eq!(next_run(utc("2026-12-03T00:15:00Z"), at(0, 15)), utc("2026-12-04T00:15:00Z"));
        assert_eq!(next_run(utc("2026-12-03T23:00:00Z"), at(6, 0)), utc("2026-12-04T06:00:00Z"));
    }

    #[test]
    fn prev_run_is_the_latest_time_at_or_before_now() {
        assert_eq!(prev_run(utc("2026-12-03T01:00:00Z"), at(2, 0)), utc("2026-12-02T02:00:00Z"));
        assert_eq!(prev_run(utc("2026-12-03T02:00:00Z"), at(2, 0)), utc("2026-12-03T02:00:00Z"));
        assert_eq!(prev_run(utc("2026-12-03T03:00:00Z"), at(2, 0)), utc("2026-12-03T02:00:00Z"));
    }

    /// A task that is not ready for its first `fails` attempts.
    fn ready_after(fails: u32, calls: Arc<AtomicU32>, lasts: Arc<AtomicU32>) -> impl FnMut(Attempt) -> std::future::Ready<Outcome> {
        move |a: Attempt| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if a.last {
                lasts.fetch_add(1, Ordering::SeqCst);
            }
            assert_eq!(a.number, n);
            std::future::ready(if n > fails { Outcome::Done } else { Outcome::NotReady("down".into()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_is_tried_again_until_it_is_ready() {
        let (calls, lasts) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let out = with_retry("t", Retry::minutes(10, 120), ready_after(2, calls.clone(), lasts.clone())).await;
        assert_eq!(out, Outcome::Done);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(lasts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_stays_not_ready_gets_a_last_attempt_then_gives_up() {
        let (calls, lasts) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let start = tokio::time::Instant::now();
        let out = with_retry("t", Retry::minutes(10, 120), ready_after(u32::MAX, calls.clone(), lasts.clone())).await;
        assert_eq!(out, Outcome::NotReady("down".into()));
        // Attempts at 0, 10, ..., 110 minutes; the one at 110 is the last.
        assert_eq!(calls.load(Ordering::SeqCst), 12);
        assert_eq!(lasts.load(Ordering::SeqCst), 1);
        assert_eq!(start.elapsed(), Duration::from_secs(110 * 60));
    }

    #[tokio::test(start_paused = true)]
    async fn no_retry_means_one_last_attempt() {
        let (calls, lasts) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let out = with_retry("t", Retry::NONE, ready_after(u32::MAX, calls.clone(), lasts.clone())).await;
        assert_eq!(out, Outcome::NotReady("down".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(lasts.load(Ordering::SeqCst), 1);
    }
}
