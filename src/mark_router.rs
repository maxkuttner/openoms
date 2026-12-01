//! Routes normalized quotes from every feed into the [`MarkStore`], choosing which
//! source wins when more than one can price an instrument.
//!
//! This is the only writer, so "which source is authoritative" is decided in one
//! place rather than by whichever feed ticked last. The policy is **ranked primary
//! with staleness-driven failover**: the best-ranked source that is still producing
//! quotes owns the mark; when it goes quiet, the next one takes over and the switch
//! is logged.
//!
//! Ranking is per **venue** (the listing's own venue, `venue_source` rows): a quote
//! is only ever a mark for a listing if its product relays that venue. A product
//! with no rank for the listing's venue (not listed, disabled, or a different
//! market) is dropped — never fall back to another venue's price.
//!
//! Staleness — rather than a health/disconnect signal — is the trigger because it
//! catches the failure that a connection state cannot: a socket that is up and
//! subscribed but silently no longer delivering. A feed that stops ticking is
//! useless whether or not its TCP connection admits it.
//!
//! This is not A/B line arbitration. That is per-message sequence-number
//! reconciliation between two redundant lines of the *same* feed, at microsecond
//! granularity. This is cross-vendor, at seconds, between genuinely different books
//! — Binance and Bybit quote the same pair but are not the same market.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use dataprovider::Quote;
use gateway::md::products::products;
use gateway::stream_health::StreamHealthRegistry;
use sqlx::PgPool;
use tokio::sync::{mpsc, watch, Mutex};
use tracing::{debug, info, warn};

use crate::event_bus::{EventBus, MarkUpdate};
use crate::marks::MarkStore;
use crate::valuation::session_of;
use crate::venue_calendar::VenueCalendar;
use crate::venue_sources::VenuePolicy;

/// How long a source may go quiet before a worse-ranked source may take over.
///
/// Must exceed the natural gap between quotes on the quietest instrument a feed
/// covers, or the mark will flap between sources on an idle book.
const STALE_AFTER_SECS: i64 = 10;

/// The venue policy the running router ranks by, shared through `AppState`.
///
/// Whoever saves the policy (the admin API) calls
/// [`reload`](PolicyHandle::reload) afterwards. Every change is signalled to
/// whoever [subscribed](PolicyHandle::subscribe), so the router sweeps marks the
/// new policy no longer allows at once, not on its next quote.
#[derive(Clone)]
pub struct PolicyHandle(Arc<Shared>);

struct Shared {
    policy: ArcSwap<VenuePolicy>,
    changed: watch::Sender<()>,
    /// Serialises reloads: a reload that finishes later also read the table
    /// later, so it can never put an older policy over a newer one.
    reloading: Mutex<()>,
}

impl Default for PolicyHandle {
    fn default() -> Self {
        Self(Arc::new(Shared {
            policy: ArcSwap::from_pointee(VenuePolicy::default()),
            changed: watch::Sender::new(()),
            reloading: Mutex::new(()),
        }))
    }
}

impl PolicyHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the policy in use and signal the change.
    pub fn set(&self, policy: VenuePolicy) {
        self.0.policy.store(Arc::new(policy));
        self.0.changed.send_replace(());
    }

    /// Re-read `venue_source` and swap it in. On error the old policy stays.
    pub async fn reload(&self, pool: &PgPool) -> Result<(), sqlx::Error> {
        self.reload_with(VenuePolicy::load(pool)).await
    }

    /// [`reload`](PolicyHandle::reload) with the read supplied: `load` runs
    /// under the reload lock, so concurrent reloads apply in the order they read.
    pub async fn reload_with<E>(&self, load: impl Future<Output = Result<VenuePolicy, E>>) -> Result<(), E> {
        let _one_at_a_time = self.0.reloading.lock().await;
        let policy = load.await?;
        self.set(policy);
        Ok(())
    }

    pub fn current(&self) -> Arc<VenuePolicy> {
        self.0.policy.load_full()
    }

    /// Notified on every policy change after this call.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.0.changed.subscribe()
    }

    #[cfg(test)]
    async fn hold_reload_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.reloading.lock().await
    }
}

/// How often the router re-reads the venue calendars (for session marks).
const CALENDARS_EVERY: Duration = Duration::from_secs(60);

/// A venue whose seed failed is tried again after this long.
const SEED_RETRY: Duration = Duration::from_secs(300);

/// Which venues the router has seeded (`None`) or failed to seed, and when.
#[derive(Default)]
struct SeedBook(HashMap<String, Option<Instant>>);

impl SeedBook {
    fn due(&self, venue: &str, now: Instant) -> bool {
        match self.0.get(venue) {
            None => true,
            Some(None) => false,
            Some(Some(failed_at)) => now.saturating_duration_since(*failed_at) >= SEED_RETRY,
        }
    }
}

/// Who currently owns an instrument's mark.
struct Active {
    source: &'static str,
    rank: usize,
    at: DateTime<Utc>,
}

/// Drain quotes into the store until every feed has dropped its sender. A
/// policy change sweeps marks right away, also while no quote arrives.
pub async fn run(
    mut quotes: mpsc::Receiver<Quote>,
    marks: MarkStore,
    pool: PgPool,
    bus: EventBus,
    policy: PolicyHandle,
    health: StreamHealthRegistry,
    calendars: crate::pricing::CalendarCache,
) {
    let mut venues: HashMap<i64, String> = HashMap::new();
    let mut active: HashMap<i64, Active> = HashMap::new();
    let mut seeded = SeedBook::default();
    // Subscribe before reading the policy: a reload in between is then seen.
    let mut changes = policy.subscribe();
    let mut seen_policy = policy.current();
    let mut count: u64 = 0;
    // The venue calendars, re-read from the shared cache at most once a minute.
    let mut cals: Arc<HashMap<String, VenueCalendar>> = Arc::default();
    let mut cals_at: Option<Instant> = None;

    info!("mark router: started");

    loop {
        let q = tokio::select! {
            Ok(()) = changes.changed() => {
                refresh(&policy, &mut seen_policy, &venues, &mut active, &marks);
                continue;
            }
            q = quotes.recv() => match q {
                Some(q) => q,
                None => break,
            },
        };
        if !is_quote_usable(&q) {
            debug!(
                instrument_id = q.instrument_id,
                source = q.source_code,
                bid = q.bid,
                ask = q.ask,
                "mark router: skipping unusable quote"
            );
            continue;
        }

        let Some(venue) = venue_of(&pool, &mut venues, q.instrument_id).await else {
            debug!(instrument_id = q.instrument_id, "mark router: unknown instrument, dropping quote");
            continue;
        };

        // A listing created after boot on a new venue has no venue_source rows yet.
        ensure_seeded(
            &policy,
            &venue,
            &mut seeded,
            Instant::now(),
            |v| {
                let pool = pool.clone();
                async move { crate::venue_sources::seed(&pool, &[v]).await.map(|_| ()) }
            },
            || {
                let pool = pool.clone();
                async move { VenuePolicy::load(&pool).await }
            },
        )
        .await;

        refresh(&policy, &mut seen_policy, &venues, &mut active, &marks);
        if cals_at.is_none_or(|at| at.elapsed() >= CALENDARS_EVERY) {
            match calendars.get(&pool).await {
                Ok(c) => cals = c,
                Err(e) => debug!(error = ?e, "mark router: venue calendars unavailable; no session marks yet"),
            }
            cals_at = Some(Instant::now());
        }
        let incumbent_live = |source: &str, since: DateTime<Utc>| incumbent_still_live(&health, q.instrument_id, source, since);
        if route(&seen_policy, &venue, &mut active, &marks, &bus, &q, &incumbent_live, cals.get(&venue)) {
            count += 1;
            if count % 10_000 == 0 {
                debug!(quotes = count, "mark router: throughput");
            }
        }
    }

    info!(quotes = count, "mark router: all feeds closed, stopping");
}

/// Pick up a changed policy: sweep what it no longer allows.
fn refresh(
    policy: &PolicyHandle,
    seen: &mut Arc<VenuePolicy>,
    venues: &HashMap<i64, String>,
    active: &mut HashMap<i64, Active>,
    marks: &MarkStore,
) {
    let current = policy.current();
    if !Arc::ptr_eq(&current, seen) {
        sweep(&current, venues, active, marks);
        *seen = current;
    }
}

/// First quote for a venue with no policy rows that some product covers: seed
/// its default rows, then reload through the handle's shared reload path (the
/// same one the admin API uses, so a newer saved policy is never overwritten).
/// A failed attempt is retried after [`SEED_RETRY`]; a successful one never.
async fn ensure_seeded<S, SF, L, LF>(
    policy: &PolicyHandle,
    venue: &str,
    book: &mut SeedBook,
    now: Instant,
    seed: S,
    load: L,
) where
    S: FnOnce(String) -> SF,
    SF: Future<Output = Result<(), sqlx::Error>>,
    L: FnOnce() -> LF,
    LF: Future<Output = Result<VenuePolicy, sqlx::Error>>,
{
    if !policy.current().order(venue).is_empty()
        || !products().iter().any(|p| p.covers.venue(venue))
        || !book.due(venue, now)
    {
        return;
    }
    info!(venue, "mark router: venue has no source policy, seeding defaults");
    let outcome = match seed(venue.to_string()).await {
        Ok(()) => policy.reload_with(load()).await,
        Err(e) => Err(e),
    };
    match outcome {
        Ok(()) => {
            book.0.insert(venue.to_string(), None);
        }
        Err(e) => {
            warn!(error = %e, venue, retry_in_secs = SEED_RETRY.as_secs(), "mark router: could not seed venue sources");
            book.0.insert(venue.to_string(), Some(now));
        }
    }
}

/// After a policy change, remove every mark (and ownership record) whose source no
/// longer ranks for its listing's venue, so a disabled product's frozen price
/// cannot keep valuing positions.
fn sweep(
    policy: &VenuePolicy,
    venues: &HashMap<i64, String>,
    active: &mut HashMap<i64, Active>,
    marks: &MarkStore,
) {
    let ranks = |id: i64, source: &str| match venues.get(&id) {
        Some(v) => policy.rank(v, source).is_some(),
        None => false,
    };
    active.retain(|id, a| ranks(*id, a.source));
    let gone = marks.retain(|id, m| ranks(id, m.source));
    if !gone.is_empty() {
        info!(removed = gone.len(), "mark router: policy changed, cleared marks of products no longer serving their venue");
    }
}

/// Rank `q` by its listing's venue and, if accepted, set the mark. A product with
/// no rank for the venue is dropped.
fn route(
    policy: &VenuePolicy,
    venue: &str,
    active: &mut HashMap<i64, Active>,
    marks: &MarkStore,
    bus: &EventBus,
    q: &Quote,
    incumbent_live: &dyn Fn(&str, DateTime<Utc>) -> bool,
    cal: Option<&VenueCalendar>,
) -> bool {
    let Some(rank) = policy.rank(venue, q.source_code) else {
        debug!(
            instrument_id = q.instrument_id,
            source = q.source_code,
            venue,
            "mark router: product does not serve this venue, dropping quote"
        );
        return false;
    };
    if !accept(active, q, rank, incumbent_live) {
        return false;
    }
    apply_accepted(marks, bus, q, cal);
    true
}

/// Set the mark and mirror it on the bus's price lane, which carries every
/// accepted mark: a last-only one too (its bid/ask read 0), since it prices
/// positions just the same and the UI refetches on it. A mark inside one of
/// the venue's sessions (`cal`) is also that session's last mark.
fn apply_accepted(marks: &MarkStore, bus: &EventBus, q: &Quote, cal: Option<&VenueCalendar>) {
    let mark = marks.set(q.instrument_id, q.bid, q.ask, q.last, q.source_code, q.delayed);
    record_session(marks, q.instrument_id, mark, cal);
    bus.publish_mark(MarkUpdate::from(q));
}

/// Keep `mark` as its session's last when it falls inside one (open to close
/// plus the grace): an after-hours or pre-market quote leaves the session's
/// last mark alone, so "at close" still prices from it.
fn record_session(marks: &MarkStore, instrument_id: i64, mark: crate::marks::Mark, cal: Option<&VenueCalendar>) {
    if let Some(session) = session_of(cal, mark.ts) {
        marks.set_session(instrument_id, session, mark);
    }
}

/// Decide whether this quote may set the mark, updating ownership as a side effect.
///
/// Logs every ownership change at info: a silent failover is one you cannot
/// diagnose afterwards, and "why is the mark 0.15% off" is exactly the question
/// this answers.
fn accept(active: &mut HashMap<i64, Active>, q: &Quote, rank: usize, incumbent_live: &dyn Fn(&str, DateTime<Utc>) -> bool) -> bool {
    match active.get(&q.instrument_id) {
        None => {
            info!(
                instrument_id = q.instrument_id,
                source = q.source_code,
                rank,
                "mark router: source active"
            );
            active.insert(
                q.instrument_id,
                Active { source: q.source_code, rank, at: q.ts_recv },
            );
            true
        }
        Some(cur) if cur.source == q.source_code => {
            // Incumbent: refresh its freshness clock.
            active.insert(
                q.instrument_id,
                Active { source: q.source_code, rank, at: q.ts_recv },
            );
            true
        }
        Some(cur) if rank < cur.rank => {
            // A better source appeared (or recovered) — take over immediately.
            info!(
                instrument_id = q.instrument_id,
                from = cur.source,
                to = q.source_code,
                rank,
                "mark router: promoting better-ranked source"
            );
            active.insert(
                q.instrument_id,
                Active { source: q.source_code, rank, at: q.ts_recv },
            );
            true
        }
        Some(cur) => {
            // Worse or equal rank: only usable once the incumbent has gone quiet
            // and its stream is not live since its last quote (a quiet book on a
            // live stream is not a dead feed: don't flap to a backup).
            let quiet_for = (q.ts_recv - cur.at).num_seconds();
            if quiet_for >= STALE_AFTER_SECS && !incumbent_live(cur.source, cur.at) {
                warn!(
                    instrument_id = q.instrument_id,
                    from = cur.source,
                    to = q.source_code,
                    quiet_for_secs = quiet_for,
                    "mark router: primary stale, failing over"
                );
                active.insert(
                    q.instrument_id,
                    Active { source: q.source_code, rank, at: q.ts_recv },
                );
                true
            } else {
                false
            }
        }
    }
}

/// Whether the incumbent's quiet is a quiet book, not a dead feed: its stream
/// is live (heartbeat fresh) and has been since its last quote, and (IBKR) the
/// listing still has its line.
fn incumbent_still_live(health: &StreamHealthRegistry, instrument_id: i64, source: &str, since: DateTime<Utc>) -> bool {
    let line_gone = source == gateway::connectors::ibkr_tws::feed::SOURCE_CODE
        && gateway::connectors::ibkr_tws::feed::unsubscribed_reason(instrument_id).is_some();
    !line_gone && health.feed_live_since(source, since, Utc::now())
}

/// Can this book produce a meaningful mid?
///
/// A zero *bid* is a real price, not a missing side: a deep-OTM option quoted
/// 0.00 x 0.05 is genuinely worth about 0.025, and rejecting it would report "no
/// data" for a contract the market is actively quoting — indistinguishable from
/// having no feed at all. The missing-side sentinel is the vendor's undefined
/// price, which feeds filter out before emitting.
///
/// Genuinely unusable: no offer at all, a negative price, or a crossed book
/// (bid > ask), which means the two sides were read from inconsistent states.
fn is_usable(bid: f64, ask: f64) -> bool {
    ask > 0.0 && bid >= 0.0 && bid <= ask
}

/// The listing's venue. Immutable, so cached forever after one lookup.
pub(crate) async fn venue_of(pool: &PgPool, cache: &mut HashMap<i64, String>, instrument_id: i64) -> Option<String> {
    if let Some(v) = cache.get(&instrument_id) {
        return Some(v.clone());
    }
    let venue: String = sqlx::query_scalar("SELECT venue FROM instrument WHERE id = $1")
        .bind(instrument_id)
        .fetch_optional(pool)
        .await
        .ok()??;
    cache.insert(instrument_id, venue.clone());
    Some(venue)
}

/// A usable two-sided book, or a last-only quote (`bid == ask == 0`, `last > 0`).
fn is_quote_usable(q: &Quote) -> bool {
    is_usable(q.bid, q.ask) || (q.bid == 0.0 && q.ask == 0.0 && q.last.is_some_and(|l| l > 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(source: &'static str, at: DateTime<Utc>) -> Quote {
        Quote {
            instrument_id: 1,
            bid: 10.0,
            ask: 10.1,
            bid_size: 1,
            ask_size: 1,
            ts_recv: at,
            source_code: source,
            last: None,
            delayed: false,
        }
    }

    /// No stream health for the incumbent: staleness alone decides.
    fn dead(_: &str, _: DateTime<Utc>) -> bool {
        false
    }

    fn policy() -> VenuePolicy {
        VenuePolicy::from_rows(&[
            ("BINANCE", "BINANCE", 0, true),
            ("XCME", "IBKR_TWS", 0, true),
            ("XCME", "DATABENTO", 1, true),
            ("XNAS", "IBKR_TWS", 0, false),
        ])
    }

    fn routed(
        venue: &str,
        active: &mut HashMap<i64, Active>,
        marks: &MarkStore,
        q: &Quote,
    ) -> bool {
        route(&policy(), venue, active, marks, &EventBus::new(), q, &dead, None)
    }

    #[test]
    fn quote_from_a_product_not_relaying_the_venue_is_ignored() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        // A Bybit-feed quote for a BINANCE listing: another venue's price.
        assert!(!routed("BINANCE", &mut a, &marks, &quote("BYBIT", t(0))));
        assert!(marks.get(1).is_none());
        assert!(routed("BINANCE", &mut a, &marks, &quote("BINANCE", t(1))));
        assert_eq!(marks.get_any(1).unwrap().source, "BINANCE");
    }

    #[test]
    fn worse_ranked_relay_takes_over_once_primary_goes_quiet() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        assert!(routed("XCME", &mut a, &marks, &quote("IBKR_TWS", t(0))));
        assert!(!routed("XCME", &mut a, &marks, &quote("DATABENTO", t(5))));
        assert!(routed("XCME", &mut a, &marks, &quote("DATABENTO", t(STALE_AFTER_SECS))));
        assert_eq!(marks.get_any(1).unwrap().source, "DATABENTO");
        // Primary returns and preempts at once.
        assert!(routed("XCME", &mut a, &marks, &quote("IBKR_TWS", t(STALE_AFTER_SECS + 1))));
    }

    #[test]
    fn disabled_product_is_ignored() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        assert!(!routed("XNAS", &mut a, &marks, &quote("IBKR_TWS", t(0))));
        assert!(marks.get(1).is_none());
    }

    #[test]
    fn last_only_quote_is_kept_as_last() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        let mut q = quote("BINANCE", t(0));
        q.bid = 0.0;
        q.ask = 0.0;
        q.last = Some(42.5);
        q.delayed = true;
        assert!(is_quote_usable(&q));
        assert!(routed("BINANCE", &mut a, &marks, &q));
        let m = marks.get_any(1).unwrap();
        assert_eq!((m.bid, m.ask, m.last, m.delayed), (0.0, 0.0, Some(42.5), true));
        assert!(!m.is_two_sided());
    }

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap()
    }

    #[test]
    fn accepted_quote_is_published_on_price_lane() {
        let marks = MarkStore::new();
        let bus = EventBus::new();
        let mut price_rx = bus.subscribe_price();
        let q = quote("BINANCE", t(0));

        apply_accepted(&marks, &bus, &q, None);

        assert_eq!(price_rx.try_recv().unwrap(), MarkUpdate::from(&q));
        assert!(marks.get(q.instrument_id).is_some());
    }

    /// A last-only mark moves positions too, so the UI is told.
    #[test]
    fn a_last_only_mark_is_published_on_the_price_lane() {
        let marks = MarkStore::new();
        let bus = EventBus::new();
        let mut price_rx = bus.subscribe_price();
        let mut q = quote("BINANCE", t(0));
        (q.bid, q.ask, q.last) = (0.0, 0.0, Some(42.0));

        apply_accepted(&marks, &bus, &q, None);

        assert_eq!(price_rx.try_recv().unwrap().instrument_id, q.instrument_id);
    }

    /// Finding A: the session's last mark survives an after-hours quote.
    #[test]
    fn only_a_mark_inside_a_session_becomes_its_last() {
        use chrono::{NaiveDate, NaiveTime, TimeZone};
        let nyse = VenueCalendar {
            tz: chrono_tz::America::New_York,
            open: NaiveTime::from_hms_opt(9, 30, 0),
            close: NaiveTime::from_hms_opt(16, 0, 0),
            holidays: Default::default(),
            closed: false,
        };
        let marks = MarkStore::new();
        let at = |h, m, s| Utc.with_ymd_and_hms(2026, 12, 1, h, m, s).unwrap();
        let mark = |mid: f64, ts| crate::marks::Mark { bid: mid - 1.0, ask: mid + 1.0, last: None, ts, source: "IBKR_TWS", delayed: false };
        record_session(&marks, 1, mark(101.0, at(20, 59, 58)), Some(&nyse)); // 15:59:58 NY
        record_session(&marks, 1, mark(91.0, at(21, 30, 0)), Some(&nyse)); // 16:30 after hours
        let tue = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert_eq!(marks.get_session(1).map(|(d, m)| (d, m.mid())), Some((tue, 101.0)));
        // a crypto venue has no sessions
        record_session(&marks, 2, mark(5.0, at(12, 0, 0)), None);
        assert!(marks.get_session(2).is_none());
    }

    /// Finding B: a stream that drops out of live (IBKR 2103 reconnecting) lets a
    /// quiet incumbent be failed over; a new session after it does not cover old quotes.
    #[test]
    fn a_degraded_incumbent_stream_is_failed_over() {
        let health = StreamHealthRegistry::new();
        let h = health.handle("IBKR_TWS", "QUOTES", gateway::stream_health::StreamKind::Feed);
        h.set_live();
        let since = Utc::now();
        let live = |source: &str, at: DateTime<Utc>| incumbent_still_live(&health, 7, source, at);
        assert!(live("IBKR_TWS", since));
        h.set_connecting_because(gateway::connectors::ibkr_tws::feed::FARM_BROKEN);
        assert!(!live("IBKR_TWS", since));
        h.set_live();
        assert!(!live("IBKR_TWS", since), "quotes from before the outage are no quiet book");
        let mut a = HashMap::new();
        let mut q = quote("IBKR_TWS", since);
        q.instrument_id = 7;
        assert!(accept(&mut a, &q, 0, &live));
        let mut backup = quote("DATABENTO", since + chrono::Duration::seconds(STALE_AFTER_SECS));
        backup.instrument_id = 7;
        assert!(accept(&mut a, &backup, 1, &live));
    }

    #[test]
    fn first_source_wins_the_instrument() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &dead));
    }

    #[test]
    fn worse_ranked_source_is_ignored_while_primary_is_fresh() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &dead));
        // Bybit ticks 1s later; Binance is healthy, so Bybit must not touch the mark.
        assert!(!accept(&mut a, &quote("BYBIT", t(1)), 1, &dead));
    }

    #[test]
    fn worse_ranked_source_takes_over_once_primary_goes_quiet() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &dead));
        assert!(!accept(&mut a, &quote("BYBIT", t(5)), 1, &dead));
        // Binance silent for STALE_AFTER_SECS: Bybit is now the best live source.
        assert!(accept(&mut a, &quote("BYBIT", t(STALE_AFTER_SECS)), 1, &dead));
    }

    /// Ruling 12: a quiet book on a live stream is not a dead feed.
    #[test]
    fn a_quiet_incumbent_on_a_live_stream_keeps_the_mark() {
        let mut a = HashMap::new();
        let live = |source: &str, _: DateTime<Utc>| source == "BINANCE";
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &live));
        assert!(!accept(&mut a, &quote("BYBIT", t(STALE_AFTER_SECS * 30)), 1, &live), "no flap to the backup");
        // its stream drops: the backup takes over on its next quote
        assert!(accept(&mut a, &quote("BYBIT", t(STALE_AFTER_SECS * 31)), 1, &dead));
    }

    #[test]
    fn an_incumbent_whose_stream_dropped_still_waits_out_the_staleness() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &dead));
        assert!(!accept(&mut a, &quote("BYBIT", t(STALE_AFTER_SECS - 1)), 1, &dead));
    }

    /// The live check is about the incumbent's stream since its last quote.
    #[test]
    fn the_live_check_asks_about_the_incumbent_since_its_last_quote() {
        let mut a = HashMap::new();
        let asked = std::cell::RefCell::new(Vec::new());
        let probe = |source: &str, since: DateTime<Utc>| {
            asked.borrow_mut().push((source.to_string(), since));
            true
        };
        assert!(accept(&mut a, &quote("BINANCE", t(3)), 0, &probe));
        assert!(!accept(&mut a, &quote("BYBIT", t(60)), 1, &probe));
        assert_eq!(asked.borrow().as_slice(), &[("BINANCE".to_string(), t(3))]);
    }

    #[test]
    fn primary_reclaims_immediately_when_it_returns() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &dead));
        assert!(accept(&mut a, &quote("BYBIT", t(20)), 1, &dead)); // failed over
        // No waiting: a better-ranked source preempts as soon as it ticks again.
        assert!(accept(&mut a, &quote("BINANCE", t(21)), 0, &dead));
        assert!(!accept(&mut a, &quote("BYBIT", t(22)), 1, &dead));
    }

    #[test]
    fn incumbent_keeps_refreshing_its_own_clock() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0, &dead));
        for s in 1..30 {
            assert!(accept(&mut a, &quote("BINANCE", t(s)), 0, &dead));
        }
        // Never went stale, so the fallback still cannot preempt.
        assert!(!accept(&mut a, &quote("BYBIT", t(30)), 1, &dead));
    }

    #[test]
    fn zero_bid_is_a_real_price() {
        assert!(is_usable(0.0, 0.05));
    }

    #[test]
    fn normal_two_sided_book_is_usable() {
        assert!(is_usable(2.28, 2.29));
    }

    #[test]
    fn locked_book_is_usable() {
        assert!(is_usable(2.30, 2.30));
    }

    #[test]
    fn no_offer_is_not_a_mark() {
        assert!(!is_usable(0.0, 0.0));
        assert!(!is_usable(1.0, 0.0));
    }

    #[test]
    fn crossed_book_is_rejected() {
        assert!(!is_usable(2.50, 2.40));
    }

    #[test]
    fn negative_price_is_rejected() {
        assert!(!is_usable(-1.0, 2.0));
    }

    #[test]
    fn disabling_the_only_product_clears_its_mark() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        assert!(routed("BINANCE", &mut a, &marks, &quote("BINANCE", t(0))));
        let venues = HashMap::from([(1_i64, "BINANCE".to_string())]);
        sweep(&policy(), &venues, &mut a, &marks);
        assert!(marks.get(1).is_some(), "still enabled: kept");
        let off = VenuePolicy::from_rows(&[("BINANCE", "BINANCE", 0, false)]);
        sweep(&off, &venues, &mut a, &marks);
        assert!(marks.get_any(1).is_none());
        assert!(a.is_empty());
    }

    fn ok_seed(_: String) -> std::future::Ready<Result<(), sqlx::Error>> {
        std::future::ready(Ok(()))
    }

    fn loads(p: VenuePolicy) -> impl FnOnce() -> std::future::Ready<Result<VenuePolicy, sqlx::Error>> {
        move || std::future::ready(Ok(p))
    }

    #[tokio::test]
    async fn first_quote_for_an_unseeded_covered_venue_seeds_once_then_is_marked() {
        let handle = PolicyHandle::new();
        let mut seeded = SeedBook::default();
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        let q = quote("BINANCE", t(0));
        assert!(!route(&handle.current(), "BINANCE", &mut a, &marks, &EventBus::new(), &q, &dead, None));

        let now = Instant::now();
        ensure_seeded(&handle, "BINANCE", &mut seeded, now, ok_seed, loads(policy())).await;
        assert!(route(&handle.current(), "BINANCE", &mut a, &marks, &EventBus::new(), &q, &dead, None));

        // Not attempted again, even if the policy is empty again.
        handle.set(VenuePolicy::default());
        let later = now + SEED_RETRY * 2;
        ensure_seeded(&handle, "BINANCE", &mut seeded, later, |_| async { panic!("seeded twice") }, loads(policy())).await;
        // A venue no product covers is never seeded.
        ensure_seeded(&handle, "NOWHERE", &mut seeded, later, |_| async { panic!("uncovered") }, loads(policy())).await;
    }

    /// The router reloads through the handle (under its reload lock), never by
    /// storing a policy it read earlier: an admin reload in progress finishes
    /// first, and the router's own reload then reads the table after it.
    #[tokio::test]
    async fn router_seed_uses_the_shared_reload_path() {
        let handle = PolicyHandle::new();
        let changes = handle.subscribe();
        let admin_reloading = handle.hold_reload_lock().await;
        let router = {
            let handle = handle.clone();
            tokio::spawn(async move {
                let mut seeded = SeedBook::default();
                ensure_seeded(&handle, "BINANCE", &mut seeded, Instant::now(), ok_seed, loads(policy())).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!router.is_finished(), "waits for the reload in progress");
        assert!(handle.current().order("BINANCE").is_empty());
        drop(admin_reloading);
        router.await.unwrap();
        assert_eq!(handle.current().rank("BINANCE", "BINANCE"), Some(0));
        assert!(changes.has_changed().unwrap(), "subscribers are told");
    }

    #[tokio::test]
    async fn a_failed_router_seed_is_retried() {
        let handle = PolicyHandle::new();
        let mut seeded = SeedBook::default();
        let now = Instant::now();
        let failing = |_: String| async { Err::<(), _>(sqlx::Error::PoolClosed) };
        ensure_seeded(&handle, "BINANCE", &mut seeded, now, failing, loads(policy())).await;
        assert!(handle.current().order("BINANCE").is_empty());

        // Not hammered: nothing within the backoff.
        let soon = now + SEED_RETRY - Duration::from_secs(1);
        ensure_seeded(&handle, "BINANCE", &mut seeded, soon, |_| async { panic!("retried too soon") }, loads(policy())).await;

        // A failed reload after a good seed also counts as a failure.
        let failed_load = || async { Err::<VenuePolicy, _>(sqlx::Error::PoolClosed) };
        ensure_seeded(&handle, "BINANCE", &mut seeded, now + SEED_RETRY, ok_seed, failed_load).await;
        assert!(handle.current().order("BINANCE").is_empty());

        ensure_seeded(&handle, "BINANCE", &mut seeded, now + SEED_RETRY * 2, ok_seed, loads(policy())).await;
        assert_eq!(handle.current().rank("BINANCE", "BINANCE"), Some(0));
    }

    /// Disabling a product clears its mark through the reload signal alone: no
    /// quote arrives after the reload.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_reload_clears_a_disabled_products_mark_without_new_quotes() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        sqlx::query("INSERT INTO venue (code, name, status) VALUES ('BINANCE', 'Binance', 'ACTIVE') ON CONFLICT (code) DO NOTHING")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO currency (code, name) VALUES ('USDT', 'Tether') ON CONFLICT (code) DO NOTHING")
            .execute(&pool).await.unwrap();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ('BTCUSDT', 'BINANCE', 'BTC/USDT', 'CRYPTO', 'SPOT', 'USDT', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO venue_source (venue, product, rank, enabled) VALUES ('BINANCE', 'BINANCE', 0, true)")
            .execute(&pool).await.unwrap();

        let handle = PolicyHandle::new();
        handle.reload(&pool).await.unwrap();
        let marks = MarkStore::new();
        let (tx, rx) = mpsc::channel(8);
        let router = tokio::spawn(run(rx, marks.clone(), pool.clone(), EventBus::new(), handle.clone(), StreamHealthRegistry::new(), crate::pricing::CalendarCache::default()));

        let mut q = quote("BINANCE", Utc::now());
        q.instrument_id = id;
        tx.send(q).await.unwrap();
        let marked = wait_until(|| marks.get_any(id).is_some()).await;
        assert!(marked, "the quote is marked");

        sqlx::query("UPDATE venue_source SET enabled = false WHERE venue = 'BINANCE'").execute(&pool).await.unwrap();
        handle.reload(&pool).await.unwrap();
        let cleared = wait_until(|| marks.get_any(id).is_none()).await;
        assert!(cleared, "the disabled product's mark is cleared without another quote");

        drop(tx);
        router.await.unwrap();
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cond()
    }
}
