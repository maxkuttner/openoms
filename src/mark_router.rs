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
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use dataprovider::Quote;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::event_bus::{EventBus, MarkUpdate};
use crate::marks::MarkStore;
use crate::venue_sources::VenuePolicy;

/// How long a source may go quiet before a worse-ranked source may take over.
///
/// Must exceed the natural gap between quotes on the quietest instrument a feed
/// covers, or the mark will flap between sources on an idle book.
const STALE_AFTER_SECS: i64 = 10;

/// The venue policy the running router ranks by, shared through `AppState`.
///
/// Whoever saves the policy (the admin API) calls
/// [`reload`](PolicyHandle::reload) afterwards; the router picks the new policy
/// up on its next quote.
#[derive(Clone, Default)]
pub struct PolicyHandle(Arc<ArcSwap<VenuePolicy>>);

impl PolicyHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the policy in use.
    pub fn set(&self, policy: VenuePolicy) {
        self.0.store(Arc::new(policy));
    }

    /// Re-read `venue_source` and swap it in. On error the old policy stays.
    pub async fn reload(&self, pool: &PgPool) -> Result<(), sqlx::Error> {
        self.set(VenuePolicy::load(pool).await?);
        Ok(())
    }

    pub fn current(&self) -> Arc<VenuePolicy> {
        self.0.load_full()
    }
}

/// Who currently owns an instrument's mark.
struct Active {
    source: &'static str,
    rank: usize,
    at: DateTime<Utc>,
}

/// Drain quotes into the store until every feed has dropped its sender.
pub async fn run(
    mut quotes: mpsc::Receiver<Quote>,
    marks: MarkStore,
    pool: PgPool,
    bus: EventBus,
    policy: PolicyHandle,
) {
    let mut venues: HashMap<i64, String> = HashMap::new();
    let mut active: HashMap<i64, Active> = HashMap::new();
    let mut count: u64 = 0;

    info!("mark router: started");

    while let Some(q) = quotes.recv().await {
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

        if route(&policy.current(), &venue, &mut active, &marks, &bus, &q) {
            count += 1;
            if count % 10_000 == 0 {
                debug!(quotes = count, "mark router: throughput");
            }
        }
    }

    info!(quotes = count, "mark router: all feeds closed, stopping");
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
    if !accept(active, q, rank) {
        return false;
    }
    apply_accepted(marks, bus, q);
    true
}

/// Set the mark and mirror it on the bus's price lane, which carries every
/// accepted two-sided mark (a last-only mark has no bid/ask to publish).
fn apply_accepted(marks: &MarkStore, bus: &EventBus, q: &Quote) {
    marks.set(q.instrument_id, q.bid, q.ask, q.last, q.source_code, q.delayed);
    if is_usable(q.bid, q.ask) {
        bus.publish_mark(MarkUpdate::from(q));
    }
}

/// Decide whether this quote may set the mark, updating ownership as a side effect.
///
/// Logs every ownership change at info: a silent failover is one you cannot
/// diagnose afterwards, and "why is the mark 0.15% off" is exactly the question
/// this answers.
fn accept(active: &mut HashMap<i64, Active>, q: &Quote, rank: usize) -> bool {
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
            // Worse or equal rank: only usable if the incumbent has gone quiet.
            let quiet_for = (q.ts_recv - cur.at).num_seconds();
            if quiet_for >= STALE_AFTER_SECS {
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
async fn venue_of(pool: &PgPool, cache: &mut HashMap<i64, String>, instrument_id: i64) -> Option<String> {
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
        route(&policy(), venue, active, marks, &EventBus::new(), q)
    }

    #[test]
    fn quote_from_a_product_not_relaying_the_venue_is_ignored() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        // A Bybit-feed quote for a BINANCE listing: another venue's price.
        assert!(!routed("BINANCE", &mut a, &marks, &quote("BYBIT", t(0))));
        assert!(marks.get(1).is_none());
        assert!(routed("BINANCE", &mut a, &marks, &quote("BINANCE", t(1))));
        assert_eq!(marks.get(1).unwrap().source, "BINANCE");
    }

    #[test]
    fn worse_ranked_relay_takes_over_once_primary_goes_quiet() {
        let (mut a, marks) = (HashMap::new(), MarkStore::new());
        assert!(routed("XCME", &mut a, &marks, &quote("IBKR_TWS", t(0))));
        assert!(!routed("XCME", &mut a, &marks, &quote("DATABENTO", t(5))));
        assert!(routed("XCME", &mut a, &marks, &quote("DATABENTO", t(STALE_AFTER_SECS))));
        assert_eq!(marks.get(1).unwrap().source, "DATABENTO");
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
        let m = marks.get(1).unwrap();
        assert_eq!((m.bid, m.ask, m.last, m.delayed), (0.0, 0.0, Some(42.5), true));
        assert_eq!(m.mid(), 42.5);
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

        apply_accepted(&marks, &bus, &q);

        assert_eq!(price_rx.try_recv().unwrap(), MarkUpdate::from(&q));
        assert!(marks.get(q.instrument_id).is_some());
    }

    #[test]
    fn first_source_wins_the_instrument() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0));
    }

    #[test]
    fn worse_ranked_source_is_ignored_while_primary_is_fresh() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0));
        // Bybit ticks 1s later; Binance is healthy, so Bybit must not touch the mark.
        assert!(!accept(&mut a, &quote("BYBIT", t(1)), 1));
    }

    #[test]
    fn worse_ranked_source_takes_over_once_primary_goes_quiet() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0));
        assert!(!accept(&mut a, &quote("BYBIT", t(5)), 1));
        // Binance silent for STALE_AFTER_SECS: Bybit is now the best live source.
        assert!(accept(&mut a, &quote("BYBIT", t(STALE_AFTER_SECS)), 1));
    }

    #[test]
    fn primary_reclaims_immediately_when_it_returns() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0));
        assert!(accept(&mut a, &quote("BYBIT", t(20)), 1)); // failed over
        // No waiting: a better-ranked source preempts as soon as it ticks again.
        assert!(accept(&mut a, &quote("BINANCE", t(21)), 0));
        assert!(!accept(&mut a, &quote("BYBIT", t(22)), 1));
    }

    #[test]
    fn incumbent_keeps_refreshing_its_own_clock() {
        let mut a = HashMap::new();
        assert!(accept(&mut a, &quote("BINANCE", t(0)), 0));
        for s in 1..30 {
            assert!(accept(&mut a, &quote("BINANCE", t(s)), 0));
        }
        // Never went stale, so the fallback still cannot preempt.
        assert!(!accept(&mut a, &quote("BYBIT", t(30)), 1));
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
}
