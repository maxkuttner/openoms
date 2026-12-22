//! In-memory registry of recurring background loops.
//!
//! Each loop registers a [`JobSpec`] and reports every pass with [`run`].
//! The registry keeps the last pass, an idle counter and the stale rule.
//! Rows for passes that did something go to a bounded channel with
//! `try_send`, so recording never blocks and never fails a loop.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use super::schedule;

const NOTE_MAX: usize = 200;
const SLOW_PERIOD: Duration = Duration::from_secs(3600);
const STALE_FLOOR: Duration = Duration::from_secs(60);
const DAILY_GRACE: i64 = 3600;
/// Seconds in which a repeat of the last stored status is merged.
const MERGE_WINDOW: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Every(Duration),
    /// Wakes on an event, and at least once per `fallback`.
    OnEvent { fallback: Duration },
    Daily { hour: u32, minute: u32 },
    /// Pure event job: no timer.
    Event,
}

impl Schedule {
    pub fn period(&self) -> Option<Duration> {
        match self {
            Self::Every(d) => Some(*d),
            Self::OnEvent { fallback } => Some(*fallback),
            Self::Daily { .. } => Some(Duration::from_secs(86_400)),
            Self::Event => None,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::Every(d) => format!("every {}", span_text(*d)),
            Self::OnEvent { fallback } => format!("on event, at least every {}", span_text(*fallback)),
            Self::Daily { hour, minute } => format!("daily {hour:02}:{minute:02} UTC"),
            Self::Event => "on event".to_string(),
        }
    }

    /// A slow job runs once an hour or less often.
    pub fn is_slow(&self) -> bool {
        self.period().is_some_and(|p| p >= SLOW_PERIOD)
    }
}

fn span_text(d: Duration) -> String {
    let s = d.as_secs();
    if s != 0 && s % 3600 == 0 {
        format!("{} h", s / 3600)
    } else if s != 0 && s % 60 == 0 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct JobSpec {
    pub name: &'static str,
    /// What the cockpit calls it ("Order reconciliation"); `name` stays the key.
    pub title: &'static str,
    pub description: &'static str,
    pub schedule: Schedule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pass {
    /// Nothing to do this time.
    Idle,
    Done(String),
    Failed(String),
}

impl Pass {
    pub fn done(note: impl Into<String>) -> Pass {
        Pass::Done(cap_note(&note.into()))
    }

    pub fn failed(note: impl Into<String>) -> Pass {
        Pass::Failed(cap_note(&note.into()))
    }
}

/// At most 200 characters; line breaks become spaces.
pub fn cap_note(s: &str) -> String {
    s.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).take(NOTE_MAX).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Ok,
    Failed,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
        }
    }
}

/// One stored row: a pass that did something, or an idle pass of a slow job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub status: RunStatus,
    pub note: String,
    pub skipped_passes: i32,
}

/// Where a job stands now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PassStatus {
    Running,
    Ok,
    Failed,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct JobState {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub schedule_text: String,
    pub period_seconds: Option<u64>,
    pub status: PassStatus,
    pub stale: bool,
    pub last_pass_at: Option<DateTime<Utc>>,
    pub passes_since_last_run: u32,
    pub next_expected_at: Option<DateTime<Utc>>,
}

struct Entry {
    spec: JobSpec,
    registered_at: DateTime<Utc>,
    /// Since when a pass runs (the oldest of the running ones).
    running_since: Option<DateTime<Utc>>,
    /// Passes running now. More than one only for a job several tasks share.
    running: u32,
    last_pass_at: Option<DateTime<Utc>>,
    last_status: Option<RunStatus>,
    idle_count: u32,
    /// The last stored row: when it finished and its status.
    last_stored: Option<(DateTime<Utc>, RunStatus)>,
    /// Passes not stored since then, because they repeated that row.
    merged: u32,
}

pub struct Registry {
    jobs: Mutex<HashMap<&'static str, Entry>>,
    writer: OnceLock<mpsc::Sender<(String, Run)>>,
    dropped: AtomicU64,
}

/// Clears `running_since` when the pass ends, also when it is dropped.
struct RunGuard<'a> {
    registry: &'a Registry,
    name: &'static str,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if let Some(e) = self.registry.lock().get_mut(self.name) {
            e.running = e.running.saturating_sub(1);
            if e.running == 0 {
                e.running_since = None;
            }
        }
    }
}

impl Registry {
    pub fn new(writer: Option<mpsc::Sender<(String, Run)>>) -> Registry {
        let r = Registry { jobs: Mutex::new(HashMap::new()), writer: OnceLock::new(), dropped: AtomicU64::new(0) };
        if let Some(w) = writer {
            let _ = r.writer.set(w);
        }
        r
    }

    /// Sets the writer once. Passes before this only update memory.
    pub fn attach_writer(&self, writer: mpsc::Sender<(String, Run)>) {
        if self.writer.set(writer).is_err() {
            tracing::warn!("job registry already has a writer; the new one is ignored");
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<&'static str, Entry>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn register(&self, spec: &JobSpec) {
        self.register_at(spec, Utc::now());
    }

    fn register_at(&self, spec: &JobSpec, now: DateTime<Utc>) {
        self.lock().entry(spec.name).or_insert(Entry {
            spec: *spec,
            registered_at: now,
            running_since: None,
            running: 0,
            last_pass_at: None,
            last_status: None,
            idle_count: 0,
            last_stored: None,
            merged: 0,
        });
    }

    /// Run one pass of `name` and record it. `f` always runs.
    /// One pass of a name runs at a time: a loop is a single task.
    pub async fn run<F, Fut>(&self, name: &'static str, f: F)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Pass>,
    {
        let started = Utc::now();
        if let Some(e) = self.lock().get_mut(name) {
            e.running += 1;
            e.running_since.get_or_insert(started);
        }
        let guard = RunGuard { registry: self, name };
        let pass = f().await;
        self.record(name, started, Utc::now(), pass);
        drop(guard);
    }

    pub fn record(&self, name: &str, started_at: DateTime<Utc>, finished_at: DateTime<Utc>, pass: Pass) {
        let row = {
            let mut jobs = self.lock();
            let Some(e) = jobs.get_mut(name) else { return };
            e.last_pass_at = Some(finished_at);
            let pass = match pass {
                Pass::Idle => Pass::Idle,
                Pass::Done(n) => Pass::Done(cap_note(&n)),
                Pass::Failed(n) => Pass::Failed(cap_note(&n)),
            };
            let (status, note) = match pass {
                Pass::Idle if e.spec.schedule.is_slow() => (RunStatus::Ok, Some("nothing to do".to_string())),
                Pass::Idle => (RunStatus::Ok, None),
                Pass::Done(note) => (RunStatus::Ok, Some(note)),
                Pass::Failed(note) => (RunStatus::Failed, Some(note)),
            };
            e.last_status = Some(status);
            match note {
                None => {
                    e.idle_count = e.idle_count.saturating_add(1);
                    None
                }
                Some(_) if repeats_last(e, status, finished_at) => {
                    e.merged = e.merged.saturating_add(1);
                    None
                }
                Some(note) => {
                    let note = with_merged(note, e.merged);
                    e.merged = 0;
                    // Without a writer nothing is stored, so nothing is merged later.
                    e.last_stored = self.writer.get().map(|_| (finished_at, status));
                    let skipped_passes = i32::try_from(e.idle_count).unwrap_or(i32::MAX);
                    e.idle_count = 0;
                    Some(Run { started_at, finished_at, status, note, skipped_passes })
                }
            }
        };
        if let Some(row) = row {
            self.send(name, row);
        }
    }

    /// Marks a pass that did nothing worth a count or a row, for example a retry
    /// that found the venue not ready.
    pub fn touch(&self, name: &str) {
        if let Some(e) = self.lock().get_mut(name) {
            e.last_pass_at = Some(Utc::now());
        }
    }

    pub fn panicked(&self, name: &str, error: &str) {
        let now = Utc::now();
        let row = {
            let mut jobs = self.lock();
            let Some(e) = jobs.get_mut(name) else { return };
            e.running = 0;
            e.running_since = None;
            e.last_status = Some(RunStatus::Failed);
            // A panic loop must not flush the history: repeats are merged.
            if repeats_last(e, RunStatus::Failed, now) {
                e.merged = e.merged.saturating_add(1);
                return;
            }
            e.last_stored = self.writer.get().map(|_| (now, RunStatus::Failed));
            let note = with_merged(cap_note(&format!("restarted after panic: {error}")), e.merged);
            e.merged = 0;
            let skipped_passes = i32::try_from(e.idle_count).unwrap_or(i32::MAX);
            e.idle_count = 0;
            Run { started_at: now, finished_at: now, status: RunStatus::Failed, note, skipped_passes }
        };
        self.send(name, row);
    }

    /// Never waits: a full or closed channel drops the row and counts it.
    fn send(&self, name: &str, row: Run) {
        let Some(w) = self.writer.get() else { return };
        if w.try_send((name.to_string(), row)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub fn dropped_rows(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self, now: DateTime<Utc>) -> Vec<JobState> {
        let jobs = self.lock();
        let mut out: Vec<JobState> = jobs.values().map(|e| state_of(e, now)).collect();
        out.sort_by_key(|s| s.name);
        out
    }
}

/// A pass with the same status as the last stored row, within the merge window.
/// Adds the count of merged passes to a note, inside the note limit.
fn with_merged(note: String, merged: u32) -> String {
    if merged == 0 {
        return note;
    }
    let tail = format!(" (+{merged} similar passes)");
    let head: String = note.chars().take(NOTE_MAX - tail.chars().count().min(NOTE_MAX)).collect();
    format!("{head}{tail}")
}

fn repeats_last(e: &Entry, status: RunStatus, at: DateTime<Utc>) -> bool {
    // An event job runs rarely and one run is one fact: every run is stored.
    e.spec.schedule != Schedule::Event
        && e.last_stored
        .is_some_and(|(t, s)| s == status && (at - t).num_seconds() < MERGE_WINDOW)
}

fn state_of(e: &Entry, now: DateTime<Utc>) -> JobState {
    let reference = e.last_pass_at.unwrap_or(e.registered_at);
    let secs = |d: Duration| i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
    let (stale, next_expected_at) = match e.spec.schedule {
        Schedule::Every(p) | Schedule::OnEvent { fallback: p } => {
            let limit = secs((p * 3).max(STALE_FLOOR));
            ((now - reference).num_seconds() > limit, Some(reference + chrono::Duration::seconds(secs(p))))
        }
        Schedule::Daily { hour, minute } => {
            let at = schedule::at(hour, minute);
            let expected = schedule::prev_run(now, at);
            let ran = e.last_pass_at.is_some_and(|t| t >= expected);
            let stale = now > expected + chrono::Duration::seconds(DAILY_GRACE)
                && !ran
                && e.registered_at < expected;
            (stale, Some(schedule::next_run(now, at)))
        }
        Schedule::Event => (false, None),
    };
    let status = if e.running_since.is_some() {
        PassStatus::Running
    } else {
        match e.last_status {
            Some(RunStatus::Ok) => PassStatus::Ok,
            Some(RunStatus::Failed) => PassStatus::Failed,
            None => PassStatus::Unknown,
        }
    };
    JobState {
        name: e.spec.name,
        title: e.spec.title,
        description: e.spec.description,
        schedule_text: e.spec.schedule.text(),
        period_seconds: e.spec.schedule.period().map(|p| p.as_secs()),
        status,
        stale,
        last_pass_at: e.last_pass_at,
        passes_since_last_run: e.idle_count,
        next_expected_at,
    }
}

static GLOBAL: OnceLock<Registry> = OnceLock::new();

/// The process-wide registry. Without `init` it has no writer.
pub fn global() -> &'static Registry {
    GLOBAL.get_or_init(|| Registry::new(None))
}

/// Attaches the writer to the global registry, also after loops started.
pub fn init(writer: mpsc::Sender<(String, Run)>) {
    global().attach_writer(writer);
}

/// Spawns the writer task and attaches it to the global registry.
/// Call once at boot, inside the runtime, after the pool is ready.
pub fn start(pool: sqlx::PgPool) {
    let (tx, _handle) = spawn_writer(pool);
    init(tx);
}

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WARN_EVERY: Duration = Duration::from_secs(60);

/// The writer only drains the channel. A failed write is logged (at most
/// once a minute) and dropped; the task ends only when all senders are gone.
pub(crate) fn spawn_writer(
    pool: sqlx::PgPool,
) -> (mpsc::Sender<(String, Run)>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<(String, Run)>(256);
    let handle = tokio::spawn(async move {
        let mut last_warn: Option<std::time::Instant> = None;
        while let Some((job, run)) = rx.recv().await {
            let result = tokio::time::timeout(WRITE_TIMEOUT, super::run_store::insert(&pool, &job, &run)).await;
            let error = match result {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e.to_string(),
                Err(_) => "timed out".to_string(),
            };
            if last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
                tracing::warn!(job = %job, error = %error, "job run row not stored");
                last_warn = Some(std::time::Instant::now());
            }
        }
    });
    (tx, handle)
}

pub fn register(spec: &JobSpec) {
    global().register(spec);
}

pub async fn run<F, Fut>(name: &'static str, f: F)
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Pass>,
{
    global().run(name, f).await;
}

pub fn touch(name: &str) {
    global().touch(name);
}

pub fn panicked(name: &str, error: &str) {
    global().panicked(name, error);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Every loop that registers a spec, with its expected name and period.
    fn fast_specs() -> Vec<(JobSpec, &'static str, Schedule)> {
        let s = |n| Duration::from_secs(n);
        vec![
            (crate::risk_watch::JOB, "risk_watch", Schedule::OnEvent { fallback: s(30) }),
            (crate::approvals::JOB, "approval_expiry", Schedule::Every(s(60))),
            (crate::stop_watch::JOB, "stop_watch", Schedule::OnEvent { fallback: s(30) }),
            (crate::contingency::JOB, "contingency_sweep", Schedule::Every(s(30))),
            (crate::allocations::finalize::JOB, "allocation_finalize", Schedule::OnEvent { fallback: s(5) }),
            (crate::tca::sweep::JOB, "tca_sweep", Schedule::Every(s(60))),
            (crate::algos::run::JOB, "algo_scheduler", Schedule::OnEvent { fallback: s(5) }),
            (crate::closes::JOB, "closes", Schedule::Every(s(60))),
            (crate::data_plans::FLUSH_JOB, "data_plan_flush", Schedule::Every(s(5))),
        ]
    }

    #[test]
    fn fast_loops_register_with_the_right_schedule() {
        for (spec, name, schedule) in fast_specs() {
            assert_eq!(spec.name, name);
            assert_eq!(spec.schedule, schedule, "{name}");
            assert!(!spec.schedule.is_slow(), "{name}");
            assert!(!spec.description.is_empty(), "{name}");
        }
    }

    /// The slow and daily loops, with their expected name and schedule.
    fn slow_specs() -> Vec<(JobSpec, &'static str, Schedule)> {
        let h = |n: u64| Duration::from_secs(n * 3600);
        let daily = |hour, minute| Schedule::Daily { hour, minute };
        vec![
            (crate::expiry::JOB, "expiry", Schedule::Every(h(1))),
            (crate::sessions::SWEEP_JOB, "session_sweep", Schedule::Every(h(1))),
            (crate::bar_store::JOB, "bar_prune", Schedule::Every(h(1))),
            (crate::jobs::eod_sweep::JOB, "eod_sweep", daily(0, 15)),
            (crate::derivatives_api::JOB, "contract_refresh", daily(2, 0)),
            (crate::instruments_import::JOB, "ibkr_instrument_refresh", daily(6, 0)),
            (crate::futures::sync::JOB, "futures_sync", Schedule::Every(h(24))),
            (crate::data_plans::DETECT_JOB, "data_plan_detect", Schedule::Every(h(24))),
            (crate::jobs::run_store::JOB, "job_run_prune", daily(3, 30)),
        ]
    }

    #[test]
    fn slow_loops_register_with_the_right_schedule() {
        for (spec, name, schedule) in slow_specs() {
            assert_eq!(spec.name, name);
            assert_eq!(spec.schedule, schedule, "{name}");
            assert!(spec.schedule.is_slow(), "{name}");
            assert!(!spec.description.is_empty(), "{name}");
        }
    }

    #[test]
    fn all_nineteen_names_are_unique() {
        let mut names: Vec<&str> = fast_specs().iter().chain(slow_specs().iter()).map(|(s, ..)| s.name).collect();
        names.push(crate::reconciler::JOB.name);
        assert_eq!(names.len(), 19);
        assert!(names.iter().all(|n| n.chars().all(|c| c.is_ascii_lowercase() || c == '_')));
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 19);
    }

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn secs(n: i64) -> chrono::Duration {
        chrono::Duration::seconds(n)
    }

    const T0: &str = "2026-12-03T10:00:00Z";

    fn every(name: &'static str, s: u64) -> JobSpec {
        JobSpec { name, title: name, description: "d", schedule: Schedule::Every(Duration::from_secs(s)) }
    }

    fn daily(name: &'static str) -> JobSpec {
        JobSpec { name, title: name, description: "d", schedule: Schedule::Daily { hour: 2, minute: 0 } }
    }

    fn event(name: &'static str) -> JobSpec {
        JobSpec { name, title: name, description: "d", schedule: Schedule::Event }
    }

    fn with_writer(cap: usize) -> (Registry, mpsc::Receiver<(String, Run)>) {
        let (tx, rx) = mpsc::channel(cap);
        (Registry::new(Some(tx)), rx)
    }

    fn state(r: &Registry, now: DateTime<Utc>, name: &str) -> JobState {
        r.snapshot(now).into_iter().find(|s| s.name == name).unwrap()
    }

    #[test]
    fn schedule_text_and_period() {
        let s30 = Schedule::Every(Duration::from_secs(30));
        let h1 = Schedule::Every(Duration::from_secs(3600));
        let on = Schedule::OnEvent { fallback: Duration::from_secs(30) };
        let d = Schedule::Daily { hour: 2, minute: 0 };
        assert_eq!(s30.text(), "every 30 s");
        assert_eq!(h1.text(), "every 1 h");
        assert_eq!(on.text(), "on event, at least every 30 s");
        assert_eq!(d.text(), "daily 02:00 UTC");
        assert_eq!(Schedule::Event.text(), "on event");
        assert_eq!(s30.period(), Some(Duration::from_secs(30)));
        assert_eq!(on.period(), Some(Duration::from_secs(30)));
        assert_eq!(Schedule::Event.period(), None);
        assert!(!s30.is_slow());
        assert!(h1.is_slow());
        assert!(d.is_slow());
        assert!(!Schedule::Event.is_slow());
    }

    #[test]
    fn cap_note_cuts_on_a_char_border() {
        let long = format!("{}é{}", "a".repeat(199), "b".repeat(50));
        let cut = cap_note(&long);
        assert_eq!(cut.chars().count(), 200);
        assert!(cut.ends_with('é'));
        assert_eq!(cap_note("a\nb\r\nc"), "a b  c");
        assert_eq!(Pass::done("x\ny"), Pass::Done("x y".into()));
    }

    #[test]
    fn idle_passes_of_a_fast_job_write_no_row() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        let end = t(T0) + secs(10);
        for _ in 0..1000 {
            r.record("j", t(T0), end, Pass::Idle);
        }
        assert!(rx.try_recv().is_err());
        let s = state(&r, end, "j");
        assert_eq!(s.passes_since_last_run, 1000);
        assert_eq!(s.last_pass_at, Some(end));
        assert_eq!(s.status, PassStatus::Ok);
    }

    #[test]
    fn a_row_keeps_the_idle_pass_count() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        let end = t(T0) + secs(10);
        for _ in 0..3 {
            r.record("j", t(T0), end, Pass::Idle);
        }
        r.record("j", t(T0), end, Pass::done("2 orders measured"));
        let (name, row) = rx.try_recv().unwrap();
        assert_eq!(name, "j");
        assert_eq!(row.skipped_passes, 3);
        assert_eq!(row.note, "2 orders measured");
        assert_eq!(row.status, RunStatus::Ok);
        assert!(rx.try_recv().is_err());
        assert_eq!(state(&r, end, "j").passes_since_last_run, 0);
    }

    #[test]
    fn idle_pass_of_a_slow_job_writes_nothing_to_do() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 3600), t(T0));
        r.record("j", t(T0), t(T0) + secs(1), Pass::Idle);
        let (_, row) = rx.try_recv().unwrap();
        assert_eq!(row.status, RunStatus::Ok);
        assert_eq!(row.note, "nothing to do");
    }

    #[test]
    fn a_failed_pass_stores_a_failed_row() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        r.record("j", t(T0), t(T0) + secs(1), Pass::failed("boom"));
        let (_, row) = rx.try_recv().unwrap();
        assert_eq!(row.status, RunStatus::Failed);
        assert_eq!(row.status.as_str(), "failed");
        assert_eq!(RunStatus::Ok.as_str(), "ok");
        assert_eq!(row.note, "boom");
        assert_eq!(state(&r, t(T0) + secs(2), "j").status, PassStatus::Failed);
    }

    #[test]
    fn interval_stale_after_three_periods() {
        let r = Registry::new(None);
        r.register_at(&every("j", 300), t(T0));
        r.record("j", t(T0), t(T0), Pass::Idle);
        assert!(!state(&r, t(T0) + secs(900), "j").stale);
        assert!(state(&r, t(T0) + secs(901), "j").stale);
    }

    #[test]
    fn interval_stale_limit_has_a_60_s_floor() {
        let r = Registry::new(None);
        r.register_at(&every("j", 5), t(T0));
        r.record("j", t(T0), t(T0), Pass::Idle);
        assert!(!state(&r, t(T0) + secs(59), "j").stale);
        assert!(state(&r, t(T0) + secs(61), "j").stale);
    }

    #[test]
    fn a_quiet_fast_job_is_not_stale() {
        let r = Registry::new(None);
        r.register_at(&every("j", 5), t(T0));
        for i in 0..100 {
            r.record("j", t(T0), t(T0) + secs(i * 5), Pass::Idle);
        }
        assert!(!state(&r, t(T0) + secs(99 * 5 + 5), "j").stale);
    }

    #[tokio::test]
    async fn overlapping_runs_do_not_clear_each_other() {
        let r = Arc::new(Registry::new(None));
        r.register(&event("j"));
        let (a, b) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
        let (a, b) = (Arc::new(a), Arc::new(b));
        let t1 = {
            let (r, a) = (r.clone(), a.clone());
            tokio::spawn(async move { r.run("j", || async move { a.notified().await; Pass::Idle }).await })
        };
        let t2 = {
            let (r, b) = (r.clone(), b.clone());
            tokio::spawn(async move { r.run("j", || async move { b.notified().await; Pass::Idle }).await })
        };
        while r.lock().get("j").unwrap().running < 2 {
            tokio::task::yield_now().await;
        }
        a.notify_one();
        t1.await.unwrap();
        assert_eq!(state(&r, Utc::now(), "j").status, PassStatus::Running);
        b.notify_one();
        t2.await.unwrap();
        assert_ne!(state(&r, Utc::now(), "j").status, PassStatus::Running);
    }

    #[test]
    fn a_panic_loop_stores_one_row_per_window() {
        let (r, mut rx) = with_writer(8);
        r.register(&every("j", 5));
        for _ in 0..5 {
            r.panicked("j", "boom");
        }
        let (_, run) = rx.try_recv().expect("the first panic is stored");
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run.note.starts_with("restarted after panic: boom"));
        assert!(rx.try_recv().is_err(), "the repeats are merged");
        assert_eq!(state(&r, Utc::now(), "j").status, PassStatus::Failed);
        // A pass that does something ends the merge: the next row carries the count.
        r.record("j", Utc::now(), Utc::now(), Pass::done("ok"));
        let (_, run) = rx.try_recv().unwrap();
        assert_eq!(run.status, RunStatus::Ok);
        assert!(run.note.ends_with("(+4 similar passes)"), "{}", run.note);
    }

    #[test]
    fn event_runs_are_never_merged() {
        let (r, mut rx) = with_writer(8);
        r.register(&event("j"));
        for i in 0..3 {
            r.record("j", t(T0), t(T0) + secs(i), Pass::done("x"));
        }
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 3);
    }

    #[test]
    fn a_hung_pass_goes_stale() {
        let r = Registry::new(None);
        r.register_at(&every("j", 5), t(T0));
        r.lock().get_mut("j").unwrap().running_since = Some(t(T0));
        let s = state(&r, t(T0) + secs(30), "j");
        assert_eq!(s.status, PassStatus::Running);
        assert!(!s.stale);
        assert!(state(&r, t(T0) + secs(61), "j").stale);
    }

    #[test]
    fn never_run_interval_job_is_stale_only_after_the_limit_from_registration() {
        let r = Registry::new(None);
        r.register_at(&every("j", 300), t(T0));
        let s = state(&r, t(T0) + secs(900), "j");
        assert_eq!(s.status, PassStatus::Unknown);
        assert!(!s.stale);
        assert!(state(&r, t(T0) + secs(901), "j").stale);
    }

    #[test]
    fn daily_is_stale_only_when_the_run_is_over_an_hour_late() {
        let r = Registry::new(None);
        r.register_at(&daily("d"), t("2026-12-02T12:00:00Z"));
        assert!(!state(&r, t("2026-12-03T02:59:00Z"), "d").stale);
        assert!(state(&r, t("2026-12-03T03:01:00Z"), "d").stale);
        r.record("d", t("2026-12-03T02:00:00Z"), t("2026-12-03T02:00:05Z"), Pass::Idle);
        assert!(!state(&r, t("2026-12-03T09:00:00Z"), "d").stale);
    }

    #[test]
    fn daily_registered_after_the_expected_time_is_not_stale() {
        let r = Registry::new(None);
        r.register_at(&daily("d"), t("2026-12-03T04:00:00Z"));
        assert!(!state(&r, t("2026-12-03T05:30:00Z"), "d").stale);
    }

    #[test]
    fn a_daily_retry_attempt_counts_as_a_pass() {
        let r = Registry::new(None);
        r.register_at(&daily("d"), t("2026-12-02T12:00:00Z"));
        r.record("d", t("2026-12-03T06:00:00Z"), t("2026-12-03T06:00:00Z"), Pass::Idle);
        assert!(!state(&r, t("2026-12-03T08:30:00Z"), "d").stale);
    }

    #[test]
    fn event_jobs_are_never_stale_and_have_no_next_run() {
        let r = Registry::new(None);
        r.register_at(&event("e"), t(T0));
        let s = state(&r, t(T0) + secs(7 * 86_400), "e");
        assert!(!s.stale);
        assert_eq!(s.next_expected_at, None);
        assert_eq!(s.period_seconds, None);
    }

    #[test]
    fn daily_next_run_comes_from_the_clock() {
        let r = Registry::new(None);
        r.register_at(&daily("d"), t("2026-12-02T00:00:00Z"));
        assert_eq!(state(&r, t("2026-12-03T01:00:00Z"), "d").next_expected_at, Some(t("2026-12-03T02:00:00Z")));
        assert_eq!(state(&r, t("2026-12-03T03:00:00Z"), "d").next_expected_at, Some(t("2026-12-04T02:00:00Z")));
    }

    #[test]
    fn interval_next_run_is_the_last_pass_plus_period() {
        let r = Registry::new(None);
        r.register_at(&every("j", 30), t(T0));
        assert_eq!(state(&r, t(T0), "j").next_expected_at, Some(t(T0) + secs(30)));
        r.record("j", t(T0), t(T0) + secs(7), Pass::Idle);
        assert_eq!(state(&r, t(T0), "j").next_expected_at, Some(t(T0) + secs(37)));
    }

    #[tokio::test]
    async fn a_full_channel_drops_the_row_and_counts_it() {
        let (r, _rx) = with_writer(1);
        r.register_at(&every("j", 5), t(T0));
        tokio::time::timeout(Duration::from_secs(1), async {
            for i in 0..3 {
                let at = t(T0) + secs(i * 61);
                r.record("j", at, at, Pass::done("x"));
            }
        })
        .await
        .unwrap();
        assert_eq!(r.dropped_rows(), 2);
    }

    #[tokio::test]
    async fn run_returns_unit_and_survives_a_missing_writer() {
        let r = Registry::new(None);
        r.register(&every("j", 5));
        r.run("j", || async { Pass::done("x") }).await;
        let s = state(&r, Utc::now(), "j");
        assert!(s.last_pass_at.is_some());
        assert_eq!(s.status, PassStatus::Ok);
        assert_eq!(r.dropped_rows(), 0);
    }

    #[test]
    fn touch_moves_last_pass_without_a_count_or_row() {
        let (r, mut rx) = with_writer(4);
        r.register(&daily("j"));
        assert!(state(&r, Utc::now(), "j").last_pass_at.is_none());
        r.touch("j");
        let s = state(&r, Utc::now(), "j");
        assert!(s.last_pass_at.is_some());
        assert_eq!(s.passes_since_last_run, 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_dropped_pass_clears_running() {
        let r = Arc::new(Registry::new(None));
        r.register(&every("j", 5));
        let r2 = r.clone();
        let task = tokio::spawn(async move {
            r2.run("j", || std::future::pending::<Pass>()).await;
        });
        while state(&r, Utc::now(), "j").status != PassStatus::Running {
            tokio::task::yield_now().await;
        }
        task.abort();
        let _ = task.await;
        assert_ne!(state(&r, Utc::now(), "j").status, PassStatus::Running);
    }

    #[tokio::test]
    async fn a_writer_attached_later_gets_the_next_row() {
        let r = Registry::new(None);
        r.register(&every("j", 5));
        r.run("j", || async { Pass::done("before") }).await;
        let (tx, mut rx) = mpsc::channel(8);
        r.attach_writer(tx);
        r.run("j", || async { Pass::done("after") }).await;
        let (_, row) = rx.try_recv().unwrap();
        assert_eq!(row.note, "after");
        assert!(rx.try_recv().is_err());
        r.attach_writer(mpsc::channel(1).0);
    }

    #[test]
    fn repeated_failures_within_a_minute_store_one_row() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        for i in 0..5 {
            let at = t(T0) + secs(i * 5);
            r.record("j", at, at, Pass::Failed("db down".into()));
        }
        assert_eq!(rx.try_recv().unwrap().1.note, "db down");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_status_flip_is_stored_at_once() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        r.record("j", t(T0), t(T0), Pass::done("a"));
        r.record("j", t(T0) + secs(1), t(T0) + secs(1), Pass::failed("b"));
        r.record("j", t(T0) + secs(2), t(T0) + secs(2), Pass::done("c"));
        let notes: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|(_, r)| r.note)
            .collect();
        assert_eq!(notes, ["a", "b", "c"]);
    }

    #[test]
    fn after_a_minute_the_row_is_stored_with_the_merged_count() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        for i in 0..4 {
            let at = t(T0) + secs(i * 20);
            r.record("j", at, at, Pass::Failed("db down".into()));
        }
        // Rows at 0 s and 60 s; the passes at 20 s and 40 s were merged.
        let first = rx.try_recv().unwrap().1;
        let second = rx.try_recv().unwrap().1;
        assert_eq!(
            (first.note.as_str(), second.note.as_str()),
            ("db down", "db down (+2 similar passes)")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn record_caps_a_raw_note() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        r.record("j", t(T0), t(T0), Pass::Done("a\n".repeat(300)));
        let (_, row) = rx.try_recv().unwrap();
        assert_eq!(row.note.chars().count(), 200);
        assert!(!row.note.contains('\n'));
    }

    #[test]
    fn panicked_stores_a_failed_row() {
        let (r, mut rx) = with_writer(8);
        r.register_at(&every("j", 5), t(T0));
        r.panicked("j", &"x".repeat(500));
        let (_, row) = rx.try_recv().unwrap();
        assert!(row.note.starts_with("restarted after panic:"));
        assert_eq!(row.note.chars().count(), 200);
        assert_eq!(row.status, RunStatus::Failed);
        assert_eq!(state(&r, t(T0), "j").status, PassStatus::Failed);
    }

    #[test]
    fn register_twice_keeps_the_first() {
        let r = Registry::new(None);
        r.register(&JobSpec { name: "j", title: "J", description: "first", schedule: Schedule::Event });
        r.register(&JobSpec { name: "j", title: "J", description: "second", schedule: Schedule::Event });
        let s = r.snapshot(Utc::now());
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].description, "first");
    }

    #[tokio::test]
    async fn an_unknown_name_is_ignored() {
        let (r, mut rx) = with_writer(8);
        let ran = std::sync::atomic::AtomicBool::new(false);
        r.run("nope", || async {
            ran.store(true, Ordering::SeqCst);
            Pass::done("x")
        })
        .await;
        r.record("nope", t(T0), t(T0), Pass::done("x"));
        r.panicked("nope", "e");
        assert!(ran.load(Ordering::SeqCst));
        assert!(rx.try_recv().is_err());
        assert!(r.snapshot(t(T0)).is_empty());
    }
}
