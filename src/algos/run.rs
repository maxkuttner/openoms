//! The algo scheduler. It reads every running algo from the database and works it toward its
//! target: one child order per slice, and a catch-up for what earlier slices did not fill.
//! A pass reads the database and the clock argument only, so a restart loses nothing.
//! Two passes at once send a slice once: the slice number comes from the last slice row,
//! and `place_slice` claims it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::child::{place_market, place_slice, resend_unrouted, Sent};
use super::place::{always_open, session_start};
use super::schedule::{self, Kind};
use super::store::{self, Algo, State};
use super::volume;
use crate::alerts::{self, NewAlert};
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::domain::orders::state::{OrderAggregateState, OrderStatus};
use crate::handlers::{internal, ApiError};
use crate::jobs::registry::{self, JobSpec, Pass, Schedule};
use crate::order_entry::{cancel_one, state_from_row, STATE_COLUMNS};
use crate::risk_watch::{log_due, Poke};
use crate::valuation::venue_open;
use crate::venue_calendar::VenueCalendar;

const TICK: Duration = Duration::from_secs(5);
const DEBOUNCE: Duration = Duration::from_secs(1);
/// A mark older than this is no mark.
const MARK_MAX_AGE_SECS: i64 = 10;
/// POV with no volume for this long raises an alert.
const POV_STALL_SECS: i64 = 300;
const MAX_REFUSALS: i64 = 3;
/// A final market child that still works after this many slice intervals is cancelled.
const FINAL_WAIT_SLICES: i64 = 3;
const EPS: f64 = 1e-9;
const ACTOR: &str = "algo";

/// Run the scheduler for good. A panic in `run` ends its task, so start it again after a short wait.
pub async fn supervise(state: AppState, poke: Poke) {
    restart_on_panic(registry::global(), JOB.name, move || run(state.clone(), poke.clone()), Duration::from_secs(5)).await
}

async fn restart_on_panic<F, Fut>(reg: &registry::Registry, job: &str, mut make: F, wait: Duration)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    loop {
        match tokio::spawn(make()).await {
            Ok(()) => return,
            Err(e) => {
                error!(error = %e, "algo scheduler stopped; restarting");
                reg.panicked(job, &e.to_string());
            }
        }
        tokio::time::sleep(wait).await;
    }
}

pub(crate) const JOB: JobSpec = JobSpec {
    name: "algo_scheduler",
    title: "Algo scheduler",
    description: "Sends the next child orders of running algos.",
    schedule: Schedule::OnEvent { fallback: TICK },
};

fn pass_of(result: Result<usize, String>) -> Pass {
    match result {
        Ok(0) => Pass::Idle,
        Ok(n) => Pass::done(format!("{n} children sent")),
        Err(e) => Pass::failed(e),
    }
}

/// Work at once (a restart must not wait), then wait for a poke or the tick, wait 1 s so a burst
/// makes one pass, and work again.
pub async fn run(state: AppState, poke: Poke) {
    registry::register(&JOB);
    loop {
        registry::run(JOB.name, || async {
            let result = pass(&state, Utc::now()).await;
            match &result {
                Ok(0) => {}
                Ok(n) => info!(sent = n, "algo scheduler: children sent"),
                Err(e) => error!(error = %e, "algo scheduler: pass failed"),
            }
            pass_of(result.map_err(|e| e.to_string()))
        })
        .await;
        poke.wait(TICK).await;
        tokio::time::sleep(DEBOUNCE).await;
        poke.drain().await;
    }
}

/// One look at every running algo, in parent id order. Returns how many children it sent.
pub async fn pass(state: &AppState, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
    pass_only(state, now, None).await
}

/// Like `pass`, but only for the given parents (`None`: all). Tests use it to stay apart.
pub async fn pass_only(state: &AppState, now: DateTime<Utc>, only: Option<&[Uuid]>) -> Result<usize, sqlx::Error> {
    let mut algos = store::running(state.pool()).await?;
    algos.retain(|a| only.map_or(true, |ids| ids.contains(&a.order_id)));
    algos.sort_by_key(|a| a.order_id);
    let mut sent = 0;
    for algo in algos {
        let id = algo.order_id;
        // One task per algo: a panic is logged and the others go on.
        match tokio::spawn({
            let state = state.clone();
            async move { work(&state, &algo, now).await }
        })
        .await
        {
            Ok(Ok(n)) => sent += n,
            Ok(Err(e)) => warn!(order_id = %id, error = %e.message, "algo scheduler: algo not handled"),
            Err(e) => error!(order_id = %id, error = %e, "algo scheduler: algo panicked; skipped"),
        }
    }
    Ok(sent)
}

/// The biggest POV volume seen for each algo, in this process. The stored sum can drop when a
/// partial live minute rolls over, and the target must not.
fn volumes() -> std::sync::MutexGuard<'static, HashMap<Uuid, f64>> {
    static MAX: OnceLock<Mutex<HashMap<Uuid, f64>>> = OnceLock::new();
    MAX.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn clamp_volume(id: Uuid, volume: f64) -> f64 {
    let mut max = volumes();
    let seen = max.entry(id).or_insert(volume);
    *seen = seen.max(volume);
    *seen
}

fn forget(id: Uuid) {
    volumes().remove(&id);
}

const OPEN: &str = "status NOT IN ('filled', 'canceled', 'rejected', 'expired')";

/// What a pass knows about one algo.
struct Job<'a> {
    state: &'a AppState,
    algo: &'a Algo,
    parent: OrderAggregateState,
    auth: AuthContext,
    instrument_id: i64,
    lot: Option<f64>,
    cal: Option<VenueCalendar>,
    now: DateTime<Utc>,
}

async fn work(state: &AppState, algo: &Algo, now: DateTime<Utc>) -> Result<usize, ApiError> {
    if now < algo.start_at {
        return Ok(0);
    }
    let pool = state.pool();
    let id = algo.order_id;
    resend_unrouted(state, id).await?;
    let row = sqlx::query(&format!("SELECT {STATE_COLUMNS}, principal_id FROM order_state WHERE order_id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| internal("failed to load the parent", e))?;
    let Some(row) = row else { return Ok(0) };
    let parent = state_from_row(&row)?;
    let end = match parent.status {
        OrderStatus::Filled => Some((State::Done, "parent filled")),
        OrderStatus::Canceled => Some((State::Canceled, "parent canceled")),
        OrderStatus::Rejected | OrderStatus::Expired => Some((State::Canceled, "parent closed")),
        OrderStatus::Armed | OrderStatus::PartiallyFilled => None,
        _ => return Ok(0),
    };
    if let Some((end, why)) = end {
        // Children still working at a venue go first; the algo state follows.
        let auth = AuthContext::machine(sqlx::Row::get(&row, "principal_id"), ACTOR.to_string());
        super::cancel::cancel_children(state, &auth, id, why).await;
        let mut conn = pool.acquire().await.map_err(|e| internal("failed to get a connection", e))?;
        store::set_state(&mut conn, id, end, None).await.map_err(|e| internal("failed to end the algo", e))?;
        forget(id);
        return Ok(0);
    }

    let instrument_id: i64 = parent.instrument_id.parse().map_err(|e| internal("bad instrument id", e))?;
    let (venue, lot): (Option<String>, Option<f64>) = sqlx::query_as("SELECT venue, lot_size::float8 FROM instrument WHERE id = $1")
        .bind(instrument_id)
        .fetch_one(pool)
        .await
        .map_err(|e| internal("failed to load the instrument", e))?;
    // No calendar for the venue: open all day. Calendars that cannot be read: closed.
    let cal = match state.calendars().get(pool).await {
        Ok(cals) => Some(venue.as_deref().and_then(|v| cals.get(v)).cloned().unwrap_or_else(always_open)),
        Err(e) => {
            warn!(order_id = %id, error = ?e, "algo scheduler: no venue calendars");
            None
        }
    };
    let auth = AuthContext::machine(sqlx::Row::get(&row, "principal_id"), ACTOR.to_string());
    let job = Job { state, algo, parent, auth, instrument_id, lot, cal, now };
    if now >= algo.end_at {
        return job.window_ended().await;
    }
    if !job.venue_open() || job.halted().await? {
        return Ok(0);
    }
    job.slice().await
}

impl Job<'_> {
    fn id(&self) -> Uuid {
        self.algo.order_id
    }

    fn venue_open(&self) -> bool {
        self.cal.as_ref().is_some_and(|c| venue_open(Some(c), self.now))
    }

    async fn halted(&self) -> Result<bool, ApiError> {
        sqlx::query_scalar("SELECT trading_state = 'HALTED' FROM portfolio WHERE id = $1::uuid")
            .bind(&self.parent.portfolio_id)
            .fetch_one(self.state.pool())
            .await
            .map_err(|e| internal("failed to read the portfolio state", e))
    }

    /// The smallest slice: one lot.
    fn min_slice(&self) -> f64 {
        self.lot.filter(|l| *l > 0.0).unwrap_or(1e-8)
    }

    /// The limit price of a child: the touch of a fresh two-sided mark, if it is within the parent limit.
    fn price(&self) -> Option<f64> {
        let mark = self.state.marks().get(self.instrument_id)?;
        if self.now.signed_duration_since(mark.ts) > chrono::Duration::seconds(MARK_MAX_AGE_SECS) {
            return None;
        }
        schedule::child_price(self.parent.side, mark.bid, mark.ask, self.algo.price_cap)
    }

    /// The newest slice: its number and due time.
    async fn last_slice(&self) -> Result<Option<(i32, DateTime<Utc>)>, ApiError> {
        sqlx::query_as("SELECT seq, due_at FROM algo_slice WHERE order_id = $1 ORDER BY seq DESC LIMIT 1")
            .bind(self.id())
            .fetch_optional(self.state.pool())
            .await
            .map_err(|e| internal("failed to read the slices", e))
    }

    /// Quantity left on the open children.
    async fn working(&self) -> Result<f64, ApiError> {
        sqlx::query_scalar(&format!(
            "SELECT COALESCE(sum(leaves_qty), 0)::float8 FROM order_state WHERE parent_order_id = $1 AND contingency = 'algo' AND {OPEN}"
        ))
        .bind(self.id())
        .fetch_one(self.state.pool())
        .await
        .map_err(|e| internal("failed to read the working children", e))
    }

    async fn cancel_children(&self, reason: &str) -> Result<(), ApiError> {
        super::cancel::cancel_children(self.state, &self.auth, self.id(), reason).await;
        Ok(())
    }

    async fn alert(&self, kind: &'static str, key: String, payload: serde_json::Value) -> Result<(), ApiError> {
        let portfolio_id = Uuid::parse_str(&self.parent.portfolio_id).map_err(|e| internal("bad portfolio id", e))?;
        let alert = NewAlert { kind, portfolio_id, instrument_id: Some(self.instrument_id), dedupe_key: key, payload };
        alerts::raise(self.state.pool(), alert).await.map_err(|e| internal("failed to raise the alert", e))?;
        Ok(())
    }

    /// Ends the algo: cancels the parent, then sets the final state and the reason. The caller has
    /// cancelled the children. Every step can run again after a crash.
    async fn stop(&self, end: State, reason: String) -> Result<usize, ApiError> {
        match cancel_one(self.state, &self.auth, self.id(), Some(reason.clone())).await {
            Ok(_) => {}
            Err(e) if e.status == StatusCode::UNPROCESSABLE_ENTITY => {}
            Err(e) => return Err(e),
        }
        let mut conn = self.state.pool().acquire().await.map_err(|e| internal("failed to get a connection", e))?;
        store::finish(&mut conn, self.id(), end, &reason).await.map_err(|e| internal("failed to end the algo", e))?;
        forget(self.id());
        Ok(0)
    }

    /// What is left of the parent is below one lot and nothing is working.
    async fn end_dust(&self) -> Result<usize, ApiError> {
        let (id, left) = (self.id(), self.parent.leaves_qty);
        let reason = format!("algo ended with a rest below one lot ({left})");
        if left > EPS {
            let payload = serde_json::json!({ "order_id": id, "left": left, "reason": reason });
            self.alert(alerts::ALGO_INCOMPLETE, format!("algo_dust:{id}"), payload).await?;
        }
        self.stop(State::Ended, reason).await
    }

    async fn stop_refused(&self) -> Result<usize, ApiError> {
        let last: Option<String> =
            sqlx::query_scalar("SELECT refused FROM algo_slice WHERE order_id = $1 AND refused IS NOT NULL ORDER BY seq DESC LIMIT 1")
                .bind(self.id())
                .fetch_optional(self.state.pool())
                .await
                .map_err(|e| internal("failed to read the refusal", e))?;
        let reason = format!("algo stopped after {MAX_REFUSALS} refused slices: {}", last.unwrap_or_else(|| "the venue rejected the children".to_string()));
        let payload = serde_json::json!({ "order_id": self.id(), "reason": reason });
        self.alert(alerts::ALGO_STALLED, format!("algo_stalled:{}:refused", self.id()), payload).await?;
        self.cancel_children(&reason).await?;
        self.stop(State::Canceled, reason).await
    }

    async fn refused_three_times(&self) -> Result<bool, ApiError> {
        let mut conn = self.state.pool().acquire().await.map_err(|e| internal("failed to get a connection", e))?;
        let n = store::recent_refusals(&mut conn, self.id(), MAX_REFUSALS).await.map_err(|e| internal("failed to read the refusals", e))?;
        Ok(n == MAX_REFUSALS)
    }

    /// The window is over. The rest is left, or sent once as a market child when the algo asks for it.
    async fn window_ended(&self) -> Result<usize, ApiError> {
        let last = self.last_slice().await?;
        // The last slice is the market child when it was due at or after the end.
        let final_sent = last.is_some_and(|(_, at)| at >= self.algo.end_at);
        if !final_sent {
            self.cancel_children("algo window ended").await?;
        }
        let working = self.working().await?;
        if final_sent {
            if working > EPS {
                // A limit child at the cap lives for one pass. A market child may work for 3 intervals.
                let wait = if self.algo.price_cap.is_some() { 0 } else { FINAL_WAIT_SLICES * self.algo.slice_secs };
                let age = last.map_or(0, |(_, at)| self.now.signed_duration_since(at).num_seconds());
                if age <= wait {
                    return Ok(0);
                }
                self.cancel_children("final order did not finish").await?;
            }
        } else if self.algo.complete_at_end && self.venue_open() {
            // The venue still has to confirm the cancels.
            if working > EPS {
                return Ok(0);
            }
            if let Some(price) = self.price() {
                let seq = last.map_or(1, |(s, _)| s + 1);
                match place_market(self.state, self.id(), seq, self.now, self.parent.leaves_qty, Some(price), self.algo.price_cap).await? {
                    Sent::Sent(_) => return Ok(1),
                    Sent::AlreadySent => return Ok(0),
                    Sent::Dust => return self.end_dust().await,
                    _ => {}
                }
            }
        }
        let unfilled = self.parent.leaves_qty;
        let reason = format!("algo ended with {unfilled} unfilled");
        let payload = serde_json::json!({ "order_id": self.id(), "unfilled": unfilled, "reason": reason });
        self.alert(alerts::ALGO_INCOMPLETE, format!("algo_incomplete:{}", self.id()), payload).await?;
        self.stop(State::Ended, reason).await
    }

    /// The target quantity done by now. `None`: no target (POV without volume).
    async fn target(&self) -> Result<Option<f64>, ApiError> {
        let (a, now) = (self.algo, self.now);
        let qty = self.parent.original_qty;
        match a.kind {
            Kind::Twap => Ok(Some(schedule::twap_target(qty, a.start_at, a.end_at, now))),
            Kind::Vwap => {
                let Some(cal) = &self.cal else { return Ok(None) };
                let (curve, _) = volume::curve(self.state.pool(), self.instrument_id, cal, now).await.map_err(|e| internal("failed to build the volume curve", e))?;
                let session = session_start(cal, a.start_at);
                if schedule::vwap_is_fallback(&curve, session, a.start_at, a.end_at) && log_due(self.id(), "vwap_fallback") {
                    warn!(order_id = %self.id(), "algo scheduler: the vwap window has no curve share; the schedule follows twap");
                }
                Ok(Some(schedule::vwap_target(qty, &curve, session, a.start_at, now, a.end_at)))
            }
            Kind::Pov => self.pov_target().await,
        }
    }

    async fn pov_target(&self) -> Result<Option<f64>, ApiError> {
        let (a, now) = (self.algo, self.now);
        let (pool, live) = (self.state.pool(), self.state.live_bars());
        let read = |e| internal("failed to read the market volume", e);
        let Some(p) = a.participation else { return Ok(None) };
        let stall = chrono::Duration::seconds(POV_STALL_SECS);
        if now - a.start_at >= stall {
            let recent = volume::market_volume(pool, live, self.instrument_id, now - stall, now).await.map_err(read)?;
            if recent.map_or(true, |v| v <= 0.0) {
                let payload = serde_json::json!({ "order_id": self.id(), "reason": "no market volume for 5 minutes" });
                self.alert(alerts::ALGO_STALLED, format!("algo_stalled:{}:no_volume", self.id()), payload).await?;
            }
        }
        let total = volume::market_volume(pool, live, self.instrument_id, a.start_at, now).await.map_err(read)?;
        Ok(total.and_then(|v| schedule::pov_target(p, clamp_volume(self.id(), v))))
    }

    /// One slice, when it is due: catch up to the target.
    async fn slice(&self) -> Result<usize, ApiError> {
        let (a, parent) = (self.algo, &self.parent);
        if self.working().await? <= EPS && parent.leaves_qty < self.min_slice() {
            return self.end_dust().await;
        }
        let last = self.last_slice().await?;
        let due = last.map_or(true, |(_, at)| at + chrono::Duration::seconds(a.slice_secs) <= self.now);
        if !due {
            return Ok(0);
        }
        let seq = last.map_or(1, |(s, _)| s + 1);
        if self.refused_three_times().await? {
            return self.stop_refused().await;
        }
        let Some(target) = self.target().await? else { return Ok(0) };
        // No price: keep the children that are working. Pulling them would leave no liquidity.
        let Some(price) = self.price() else {
            if log_due(self.id(), "no_price") {
                info!(order_id = %self.id(), "algo scheduler: no fresh price within the parent limit; the slice waits");
            }
            return Ok(0);
        };
        // The child of the last slice is old now. What it did not fill comes back through the target.
        self.cancel_children("next slice is due").await?;
        let (cum, leaves): (f64, f64) = sqlx::query_as("SELECT cum_qty::float8, leaves_qty::float8 FROM order_state WHERE order_id = $1")
            .bind(self.id())
            .fetch_one(self.state.pool())
            .await
            .map_err(|e| internal("failed to read the parent", e))?;
        let working = self.working().await?;
        let free = (leaves - working).max(0.0);
        let mut qty = schedule::slice_qty(target, cum + working, free, self.lot, self.min_slice());
        if qty <= 0.0 {
            return Ok(0);
        }
        if let (Kind::Pov, Some(p)) = (a.kind, a.participation) {
            match volume::last_minute_volume(self.state.pool(), self.instrument_id, self.now).await.map_err(|e| internal("failed to read the market volume", e))? {
                Some(minute) => qty = qty.min(schedule::pov_spike_cap(p, minute).unwrap_or(0.0)),
                // Unknown: no cap. A stall would hold back a slice that is due.
                None if log_due(self.id(), "pov_no_minute") => info!(order_id = %self.id(), "algo scheduler: no last-minute volume; no spike cap"),
                None => {}
            }
            if qty <= 0.0 {
                return Ok(0);
            }
        }
        match place_slice(self.state, self.id(), seq, self.now, qty, Some(price)).await? {
            Sent::Sent(_) => Ok(1),
            Sent::Refused(_) if self.refused_three_times().await? => self.stop_refused().await,
            Sent::Dust if working <= EPS => self.end_dust().await,
            _ => Ok(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algos::child::tests::{limit, world, W};
    use chrono::{Duration as Span, TimeZone};
    use gateway::adapter::{BrokerAdapter, BrokerError, BrokerOrderRequest, BrokerOrderResponse};
    use gateway::md::bars::{Bar, BarOrigin, BarTier};
    use std::collections::BTreeSet;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;

    #[test]
    fn algo_pass_maps_to_idle_done_failed() {
        assert_eq!(pass_of(Ok(0)), Pass::Idle);
        assert_eq!(pass_of(Ok(3)), Pass::Done("3 children sent".into()));
        assert_eq!(pass_of(Err("db down".to_string())), Pass::Failed("db down".into()));
    }

    /// A venue that gives every order its own id and counts what it gets.
    #[derive(Default)]
    struct Fake {
        submits: AtomicUsize,
        cancels: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl BrokerAdapter for Fake {
        async fn submit_order(&self, _: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
            let n = self.submits.fetch_add(1, SeqCst);
            Ok(BrokerOrderResponse { external_order_id: format!("fake-{}-{n}", Uuid::new_v4()) })
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), BrokerError> {
            self.cancels.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    struct T {
        w: W,
        v: Arc<Fake>,
    }

    impl Deref for T {
        type Target = W;
        fn deref(&self) -> &W {
            &self.w
        }
    }

    impl T {
        /// What the venue got: submits and cancels.
        fn venue(&self) -> (usize, usize) {
            (self.v.submits.load(SeqCst), self.v.cancels.load(SeqCst))
        }
    }

    async fn fake_world(suffix: &str) -> T {
        let w = world(suffix).await;
        let v = Arc::new(Fake::default());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", v.clone());
        w.state.swap_registry(registry);
        T { w, v }
    }

    /// Thursday, noon UTC.
    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()
    }

    fn at(secs: i64) -> DateTime<Utc> {
        t0() + Span::seconds(secs)
    }

    /// The window of the algo, in seconds from `t0`, with 60 s slices.
    async fn window(w: &W, start: i64, end: i64) {
        sqlx::query("UPDATE algo_order SET start_at = $2, end_at = $3, slice_secs = 60 WHERE order_id = $1")
            .bind(w.parent)
            .bind(at(start))
            .bind(at(end))
            .execute(w.state.pool())
            .await
            .unwrap();
    }

    async fn pass_at(w: &W, now: DateTime<Utc>) -> usize {
        pass_only(&w.state, now, Some(&[w.parent])).await.unwrap()
    }

    /// A pass with a fresh mark 99 / 101.
    async fn tick(w: &W, secs: i64) -> usize {
        w.state.marks().set_at(w.inst, 99.0, 101.0, at(secs));
        pass_at(w, at(secs)).await
    }

    /// A ten minute twap of 10 from `t0`.
    async fn twap(suffix: &str) -> T {
        let w = fake_world(suffix).await;
        window(&w, 0, 600).await;
        w
    }

    async fn sent_qty(w: &W) -> f64 {
        sqlx::query_scalar("SELECT COALESCE(sum(qty), 0) FROM algo_slice WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn slices(w: &W) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM algo_slice WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn children(w: &W) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM order_state WHERE parent_order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn algo_state(w: &W) -> (String, Option<String>) {
        sqlx::query_as("SELECT state, reason FROM algo_order WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn parent_status(w: &W) -> String {
        sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap()
    }

    async fn alerts_of(w: &W, kind: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM alert WHERE kind = $1 AND dedupe_key LIKE $2")
            .bind(kind)
            .bind(format!("%{}%", w.parent))
            .fetch_one(w.state.pool())
            .await
            .unwrap()
    }

    async fn close_children(w: &W, status: &str) {
        sqlx::query("UPDATE order_state SET status = $2 WHERE parent_order_id = $1").bind(w.parent).bind(status).execute(w.state.pool()).await.unwrap();
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn twap_sends_equal_slices_over_the_window() {
        let w = twap("AR1").await;
        for k in 1..=9 {
            tick(&w, 60 * k).await;
            assert!(near(sent_qty(&w).await, k as f64), "after slice {k}");
        }
        assert_eq!(slices(&w).await, 9);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pass_before_start_sends_nothing() {
        let w = fake_world("AR2").await;
        window(&w, 600, 1200).await;
        assert_eq!(tick(&w, 599).await, 0);
        assert_eq!(slices(&w).await, 0);
        assert_eq!(tick(&w, 660).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pass_between_slices_sends_nothing() {
        let w = twap("AR3").await;
        assert_eq!(tick(&w, 60).await, 1);
        assert_eq!(tick(&w, 90).await, 0);
        assert_eq!(tick(&w, 119).await, 0);
        assert_eq!(tick(&w, 120).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn vwap_front_loads_a_front_heavy_curve() {
        let w = fake_world("AR4").await;
        // A venue with a session: 14:30 to 21:00 UTC. The built-in curve is U-shaped.
        let open = Utc.with_ymd_and_hms(2026, 12, 10, 14, 30, 0).unwrap();
        use_venue_calendar(&w).await;
        sqlx::query("UPDATE algo_order SET kind = 'vwap', curve_source = 'default', start_at = $2, end_at = $3, slice_secs = 60 WHERE order_id = $1")
            .bind(w.parent)
            .bind(open)
            .bind(open + Span::minutes(60))
            .execute(w.state.pool())
            .await
            .unwrap();
        let now = open + Span::minutes(30);
        w.state.marks().set_at(w.inst, 99.0, 101.0, now);
        assert_eq!(pass_at(&w, now).await, 1);
        // A straight line would have sent 5 by now.
        assert!(sent_qty(&w).await > 5.0, "{}", sent_qty(&w).await);
    }

    /// The instrument trades on a venue with a New York session.
    async fn use_venue_calendar(w: &W) {
        sqlx::query("INSERT INTO venue (code, name) VALUES ('XTST', 'test') ON CONFLICT DO NOTHING").execute(w.state.pool()).await.unwrap();
        sqlx::query("UPDATE instrument SET venue = 'XTST' WHERE id = $1").bind(w.inst).execute(w.state.pool()).await.unwrap();
        let nyse = VenueCalendar {
            tz: chrono_tz::America::New_York,
            open: chrono::NaiveTime::from_hms_opt(9, 30, 0),
            close: chrono::NaiveTime::from_hms_opt(16, 0, 0),
            holidays: BTreeSet::new(),
            closed: false,
        };
        w.state.calendars().set_for_test(HashMap::from([("XTST".to_string(), nyse)]));
    }

    async fn minute_bars(w: &W, volumes: [f64; 3]) {
        let bars: Vec<Bar> = volumes
            .iter()
            .enumerate()
            .map(|(i, v)| Bar {
                open_time: at(-180 + 60 * i as i64),
                open: 1.0,
                high: 1.0,
                low: 1.0,
                close: 1.0,
                volume: Some(*v),
                origin: BarOrigin::Built,
                product: "TEST".into(),
            })
            .collect();
        crate::bar_store::upsert(w.state.pool(), w.inst, BarTier::M1, &bars).await.unwrap();
    }

    /// A pov parent of 1000 at 10 percent, started five minutes ago.
    async fn pov(suffix: &str) -> T {
        let w = fake_world(suffix).await;
        sqlx::query("UPDATE order_state SET original_qty = 1000, leaves_qty = 1000 WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        sqlx::query("UPDATE algo_order SET kind = 'pov', participation = 0.1, curve_source = NULL, start_at = $2, end_at = $3 WHERE order_id = $1")
            .bind(w.parent)
            .bind(at(-300))
            .bind(at(3600))
            .execute(w.state.pool())
            .await
            .unwrap();
        w
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pov_follows_market_volume() {
        let w = pov("AR5").await;
        // 1000 traded: 10 percent is 100. The last minute (500) allows 100.
        minute_bars(&w, [250.0, 250.0, 500.0]).await;
        assert_eq!(tick(&w, 0).await, 1);
        assert!(near(sent_qty(&w).await, 100.0), "{}", sent_qty(&w).await);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_pov_spike_cap_holds_back_a_burst() {
        let w = pov("AR5B").await;
        // The target is 100, but the last minute is thin: twice 10 percent of 100 is 20.
        minute_bars(&w, [450.0, 450.0, 100.0]).await;
        assert_eq!(tick(&w, 0).await, 1);
        assert!(near(sent_qty(&w).await, 20.0), "{}", sent_qty(&w).await);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pov_stalls_without_volume_and_alerts_once() {
        let w = pov("AR6").await;
        sqlx::query("UPDATE algo_order SET start_at = $2 WHERE order_id = $1").bind(w.parent).bind(at(-600)).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 0).await, 0);
        assert_eq!(tick(&w, 5).await, 0);
        assert_eq!((slices(&w).await, alerts_of(&w, "ALGO_STALLED").await), (0, 1));
        minute_bars(&w, [250.0, 250.0, 500.0]).await;
        assert_eq!(tick(&w, 10).await, 1);
        assert_eq!(alerts_of(&w, "ALGO_STALLED").await, 1);
    }

    #[test]
    fn the_pov_volume_never_drops() {
        let id = Uuid::new_v4();
        assert_eq!(clamp_volume(id, 50.0), 50.0);
        assert_eq!(clamp_volume(id, 40.0), 50.0);
        assert_eq!(clamp_volume(id, 70.0), 70.0);
        forget(id);
        assert_eq!(clamp_volume(id, 10.0), 10.0);
        forget(id);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_cancelled_child_is_refilled_by_the_next_slice() {
        let w = twap("AR7").await;
        assert_eq!(tick(&w, 60).await, 1);
        close_children(&w, "canceled").await;
        // Not due yet: nothing.
        assert_eq!(tick(&w, 90).await, 0);
        // The next slice carries the gap: target 2, nothing done.
        assert_eq!(tick(&w, 120).await, 1);
        let qty: f64 = sqlx::query_scalar("SELECT qty FROM algo_slice WHERE order_id = $1 AND seq = 2").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert!(near(qty, 2.0), "{qty}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_open_child_is_cancelled_when_the_next_slice_is_due() {
        let w = twap("AR8").await;
        assert_eq!(tick(&w, 60).await, 1);
        assert_eq!(w.venue(), (1, 0));
        assert_eq!(tick(&w, 120).await, 1);
        // Two sends and one venue cancel.
        assert_eq!(w.venue(), (2, 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_slice_waits_when_the_touch_is_beyond_the_parent_limit() {
        let w = twap("AR9").await;
        sqlx::query("UPDATE algo_order SET price_cap = 100 WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 60).await, 0);
        assert_eq!(slices(&w).await, 0);
        // The touch comes back inside the limit: the same slice goes out.
        w.state.marks().set_at(w.inst, 98.0, 100.0, at(65));
        assert_eq!(pass_at(&w, at(65)).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stale_or_one_sided_mark_sends_nothing() {
        let w = twap("AR10").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, at(60 - 11));
        assert_eq!(pass_at(&w, at(60)).await, 0);
        w.state.marks().set_at(w.inst, 99.0, 0.0, at(60));
        assert_eq!(pass_at(&w, at(60)).await, 0);
        assert_eq!(slices(&w).await, 0);
        assert_eq!(tick(&w, 61).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_closed_venue_sends_nothing_then_catches_up() {
        let w = fake_world("AR11").await;
        use_venue_calendar(&w).await;
        // 15:00 New York on Thursday to 10:00 on Friday. The venue is closed from 21:00 UTC to 14:30 UTC.
        let start = Utc.with_ymd_and_hms(2026, 12, 10, 20, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 12, 11, 15, 0, 0).unwrap();
        sqlx::query("UPDATE algo_order SET start_at = $2, end_at = $3, slice_secs = 60 WHERE order_id = $1")
            .bind(w.parent)
            .bind(start)
            .bind(end)
            .execute(w.state.pool())
            .await
            .unwrap();
        let closed = Utc.with_ymd_and_hms(2026, 12, 10, 21, 30, 0).unwrap();
        w.state.marks().set_at(w.inst, 99.0, 101.0, closed);
        assert_eq!(pass_at(&w, closed).await, 0);
        let open = Utc.with_ymd_and_hms(2026, 12, 11, 14, 45, 0).unwrap();
        w.state.marks().set_at(w.inst, 99.0, 101.0, open);
        assert_eq!(pass_at(&w, open).await, 1);
        // The gap is sent: most of the window has gone by.
        assert!(sent_qty(&w).await > 9.0, "{}", sent_qty(&w).await);

        // A listing with no calendar (24/7) never waits.
        let w = fake_world("AR11B").await;
        sqlx::query("UPDATE algo_order SET start_at = $2, end_at = $3, slice_secs = 60 WHERE order_id = $1")
            .bind(w.parent)
            .bind(start)
            .bind(end)
            .execute(w.state.pool())
            .await
            .unwrap();
        w.state.marks().set_at(w.inst, 99.0, 101.0, closed);
        assert_eq!(pass_at(&w, closed).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn end_of_window_leaves_the_rest_unfilled() {
        let w = twap("AR12").await;
        assert_eq!(tick(&w, 60).await, 1);
        assert_eq!(tick(&w, 601).await, 0);
        assert_eq!(parent_status(&w).await, "canceled");
        assert_eq!(algo_state(&w).await, ("ended".to_string(), Some("algo ended with 10 unfilled".to_string())));
        assert_eq!(alerts_of(&w, "ALGO_INCOMPLETE").await, 1);
        // The open child was cancelled at the venue.
        assert_eq!(w.venue(), (1, 1));
        // The algo is over: a later pass does nothing and raises nothing.
        assert_eq!(tick(&w, 700).await, 0);
        assert_eq!(alerts_of(&w, "ALGO_INCOMPLETE").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn end_of_window_while_the_venue_is_closed_ends_the_algo() {
        let w = fake_world("AR12B").await;
        use_venue_calendar(&w).await;
        let start = Utc.with_ymd_and_hms(2026, 12, 10, 20, 0, 0).unwrap();
        sqlx::query("UPDATE algo_order SET start_at = $2, end_at = $3, slice_secs = 60, complete_at_end = true WHERE order_id = $1")
            .bind(w.parent)
            .bind(start)
            .bind(start + Span::hours(3))
            .execute(w.state.pool())
            .await
            .unwrap();
        let closed = start + Span::hours(4);
        w.state.marks().set_at(w.inst, 99.0, 101.0, closed);
        // Closed at the end: no market child, the rest is left.
        assert_eq!(pass_at(&w, closed).await, 0);
        assert_eq!((children(&w).await, algo_state(&w).await.0), (0, "ended".to_string()));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn end_of_window_completes_with_a_market_child_when_asked() {
        let w = twap("AR13").await;
        sqlx::query("UPDATE algo_order SET complete_at_end = true WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 601).await, 1);
        let (kind, qty): (String, f64) =
            sqlx::query_as("SELECT order_type, original_qty::float8 FROM order_state WHERE parent_order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((kind.as_str(), qty), ("market", 10.0));
        // Still running: the child is working. No second child.
        assert_eq!(tick(&w, 610).await, 0);
        assert_eq!((children(&w).await, algo_state(&w).await.0), (1, "running".to_string()));
        // The child ends without a fill: the rest is left, once.
        close_children(&w, "canceled").await;
        assert_eq!(tick(&w, 620).await, 0);
        assert_eq!((children(&w).await, algo_state(&w).await.0, parent_status(&w).await), (1, "ended".to_string(), "canceled".to_string()));
        assert_eq!(alerts_of(&w, "ALGO_INCOMPLETE").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_filled_parent_ends_the_algo_as_done() {
        let w = twap("AR14").await;
        sqlx::query("UPDATE order_state SET status = 'filled', cum_qty = 10, leaves_qty = 0 WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 60).await, 0);
        assert_eq!(algo_state(&w).await.0, "done");
        assert_eq!(slices(&w).await, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_cancelled_parent_ends_the_algo_without_slices() {
        let w = twap("AR14B").await;
        sqlx::query("UPDATE order_state SET status = 'canceled' WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 60).await, 0);
        assert_eq!((algo_state(&w).await.0, slices(&w).await), ("canceled".to_string(), 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_halted_portfolio_gets_no_slices() {
        let w = twap("AR15").await;
        crate::risk_kill::tighten(&w.state, w.pf, risk::TradingState::Halted, "pm").await.unwrap();
        assert_eq!(tick(&w, 60).await, 0);
        // Nothing was tried, so nothing counts as a refusal.
        assert_eq!(slices(&w).await, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn restart_continues_the_schedule() {
        let w = twap("AR16").await;
        assert_eq!(tick(&w, 60).await, 1);
        // A new process: same database, empty memory.
        let state = crate::strategies::test_support::state(w.state.pool().clone());
        state.calendars().set_for_test(Default::default());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", w.v.clone());
        state.swap_registry(registry);
        state.marks().set_at(w.inst, 99.0, 101.0, at(61));
        assert_eq!(pass_only(&state, at(61), Some(&[w.parent])).await.unwrap(), 0);
        state.marks().set_at(w.inst, 99.0, 101.0, at(120));
        assert_eq!(pass_only(&state, at(120), Some(&[w.parent])).await.unwrap(), 1);
        assert_eq!(slices(&w).await, 2);
        assert!(near(sent_qty(&w).await, 2.0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn three_refusals_cancel_the_algo_and_alert() {
        let w = twap("AR17").await;
        // One slice of about 100 breaks this limit.
        limit(w.state.pool(), w.pf, 50.0).await;
        for k in 1..=3 {
            assert_eq!(tick(&w, 60 * k).await, 0);
        }
        assert_eq!(slices(&w).await, 3);
        let (state, reason) = algo_state(&w).await;
        assert_eq!(state, "canceled");
        assert!(reason.unwrap().contains("refused slices"));
        assert_eq!(parent_status(&w).await, "canceled");
        assert_eq!(alerts_of(&w, "ALGO_STALLED").await, 1);
        assert_eq!(tick(&w, 240).await, 0);
        assert_eq!(slices(&w).await, 3);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn two_passes_at_once_send_one_slice() {
        let w = twap("AR18").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, at(60));
        let ids = [w.parent];
        let (a, b) = tokio::join!(pass_only(&w.state, at(60), Some(&ids)), pass_only(&w.state, at(60), Some(&ids)));
        assert_eq!(a.unwrap() + b.unwrap(), 1);
        assert_eq!((children(&w).await, slices(&w).await, w.venue().0), (1, 1, 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn each_pass_sends_an_unrouted_child_again() {
        let w = twap("AR19").await;
        assert_eq!(tick(&w, 60).await, 1);
        sqlx::query("UPDATE order_state SET status = 'submitted', external_order_id = NULL, created_at = now() - interval '1 minute' WHERE parent_order_id = $1")
            .bind(w.parent)
            .execute(w.state.pool())
            .await
            .unwrap();
        // Not due: no new slice, but the stuck child goes out again.
        assert_eq!(tick(&w, 70).await, 0);
        assert_eq!((w.venue().0, children(&w).await), (2, 1));
    }

    /// The only test that runs an unfiltered pass. The time is far before any other test's window,
    /// so only this test's algo has started.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_full_pass_works_every_running_algo() {
        let w = fake_world("AR20").await;
        let start = Utc.with_ymd_and_hms(2000, 1, 3, 10, 0, 0).unwrap();
        sqlx::query("UPDATE algo_order SET start_at = $2, end_at = $3, slice_secs = 60 WHERE order_id = $1")
            .bind(w.parent)
            .bind(start)
            .bind(start + Span::minutes(10))
            .execute(w.state.pool())
            .await
            .unwrap();
        let now = start + Span::minutes(1);
        w.state.marks().set_at(w.inst, 99.0, 101.0, now);
        assert!(pass(&w.state, now).await.unwrap() >= 1);
        assert_eq!((slices(&w).await, children(&w).await), (1, 1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_filled_parent_cancels_its_working_children_first() {
        let w = twap("AR21").await;
        assert_eq!(tick(&w, 60).await, 1);
        sqlx::query("UPDATE order_state SET status = 'filled', cum_qty = 10, leaves_qty = 0 WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 120).await, 0);
        assert_eq!(w.venue(), (1, 1));
        assert_eq!(algo_state(&w).await.0, "done");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_final_child_is_a_limit_at_the_parent_cap_and_lives_one_pass() {
        let w = twap("AR22").await;
        sqlx::query("UPDATE algo_order SET complete_at_end = true, price_cap = 101 WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 601).await, 1);
        let (kind, px): (String, Option<f64>) =
            sqlx::query_as("SELECT order_type, limit_price::float8 FROM order_state WHERE parent_order_id = $1").bind(w.parent).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((kind.as_str(), px), ("limit", Some(101.0)));
        assert_eq!(w.venue(), (1, 0));
        // The next pass cancels it and ends the algo.
        assert_eq!(tick(&w, 606).await, 0);
        assert_eq!((w.venue(), algo_state(&w).await.0), ((1, 1), "ended".to_string()));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stuck_final_market_child_is_cancelled_after_three_intervals() {
        let w = twap("AR23").await;
        sqlx::query("UPDATE algo_order SET complete_at_end = true WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 601).await, 1);
        assert_eq!(tick(&w, 700).await, 0);
        assert_eq!((w.venue(), algo_state(&w).await.0), ((1, 0), "running".to_string()));
        assert_eq!(tick(&w, 601 + 181).await, 0);
        assert_eq!((w.venue(), algo_state(&w).await.0), ((1, 1), "ended".to_string()));
        assert_eq!(alerts_of(&w, "ALGO_INCOMPLETE").await, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_due_slice_without_a_price_keeps_the_working_child() {
        let w = twap("AR24").await;
        assert_eq!(tick(&w, 60).await, 1);
        w.state.marks().set_at(w.inst, 99.0, 101.0, at(120 - 30));
        assert_eq!(pass_at(&w, at(120)).await, 0);
        assert_eq!(w.venue(), (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_rest_below_one_lot_ends_the_algo_with_one_alert() {
        let w = twap("AR25").await;
        sqlx::query("UPDATE instrument SET lot_size = 1 WHERE id = $1").bind(w.inst).execute(w.state.pool()).await.unwrap();
        sqlx::query("UPDATE order_state SET cum_qty = 9.7, leaves_qty = 0.3, status = 'partially_filled' WHERE order_id = $1").bind(w.parent).execute(w.state.pool()).await.unwrap();
        assert_eq!(tick(&w, 60).await, 0);
        assert_eq!((algo_state(&w).await.0, parent_status(&w).await), ("ended".to_string(), "canceled".to_string()));
        assert_eq!(alerts_of(&w, "ALGO_INCOMPLETE").await, 1);
    }

    #[tokio::test]
    async fn the_supervisor_starts_a_panicked_task_again() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        restart_on_panic(
            &registry::Registry::new(None),
            "algo_scheduler",
            move || {
                let n = seen.fetch_add(1, SeqCst);
                async move {
                    if n == 0 {
                        panic!("a panic in run");
                    }
                }
            },
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(calls.load(SeqCst), 2);
    }

    #[tokio::test]
    async fn supervisors_record_a_panic_as_a_failed_run() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let reg = registry::Registry::new(Some(tx));
        reg.register(&JOB);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        restart_on_panic(
            &reg,
            JOB.name,
            move || {
                let n = seen.fetch_add(1, SeqCst);
                async move {
                    if n == 0 {
                        panic!("a panic in run");
                    }
                }
            },
            Duration::from_millis(1),
        )
        .await;
        let (job, run) = rx.try_recv().expect("one stored run");
        assert_eq!(job, "algo_scheduler");
        assert_eq!(run.status, registry::RunStatus::Failed);
        assert!(run.note.starts_with("restarted after panic:") && run.note.contains("a panic in run"), "{}", run.note);
        assert!(rx.try_recv().is_err());
    }
}
