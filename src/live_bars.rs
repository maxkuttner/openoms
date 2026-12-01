//! The live 1m bar of each watched listing, for the chart's current candle.
//!
//! Fed by the market data hub's tap (every watched listing's events and quote
//! lasts; see [`LiveHub::tap`]). A listing whose source streams trades gets
//! its bar from trades: volume is the summed size, and the minute is stored
//! (tier 1m, origin built, product = the trades' source) once it closes, if
//! it was watched for all of it. Without trades the bar follows the quote's
//! last price: volume unknown, shown live, never stored.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use dataprovider::{MarketEvent, Trade, TradeStream};
use gateway::md::bars::{bucket_start, Bar, BarOrigin, BarSize, BarTier};
use gateway::md::live::{LiveHub, Tapped};
use sqlx::PgPool;

use crate::mark_router::PolicyHandle;
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

/// A minute closes on the clock this long after it ends, so prints stamped
/// just before the boundary that arrive a little late still count.
const CLOSE_GRACE: Duration = Duration::seconds(2);
/// How often open minutes are checked against the clock.
const CLOSE_CHECK: std::time::Duration = std::time::Duration::from_secs(1);
/// Bar updates buffered per subscriber; a lagging one skips to newer bars.
const UPDATES_CAPACITY: usize = 64;

/// One listing's live minute.
struct Minute {
    bar: Bar,
    /// Its product's rank for the venue (lower is better).
    rank: usize,
    /// Built from trades (else from lasts).
    from_trades: bool,
    /// Watched and streamed for the whole minute with nothing lost.
    whole: bool,
    /// Closed (stored if due): later prints for it are ignored.
    closed: bool,
}

/// What is known of one product's trade stream for a listing.
#[derive(Default)]
struct Source {
    rank: usize,
    /// The feed signals its stream ([`TradeStream`]): open since then, or
    /// closed (`None`). Never signalled: nothing it builds is stored.
    signalled: bool,
    open_at: Option<DateTime<Utc>>,
    /// The minute of its latest print.
    last_print: Option<DateTime<Utc>>,
}

impl Source {
    /// Streaming trades as of `minute`: signalled open, or printing this
    /// minute or the one before.
    fn active(&self, minute: DateTime<Utc>) -> bool {
        (self.signalled && self.open_at.is_some()) || self.last_print.is_some_and(|p| minute <= p + Duration::minutes(1))
    }
}

/// One watched listing's state.
struct Listing {
    /// Since when nothing of it was missed (watching began, or the tap lagged).
    since: DateTime<Utc>,
    minute: Option<Minute>,
    /// Trade sources seen, by product.
    sources: HashMap<String, Source>,
}

/// What one event did: the bar as it now is (when it changed) and a closed
/// minute to store.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Step {
    pub update: Option<Bar>,
    pub store: Option<Bar>,
}

/// The pure bar building, by instrument id. Every event comes with its
/// product's rank for the listing's venue (`None`: not listed, disabled or
/// another market, and ignored).
#[derive(Default)]
pub(crate) struct Builder {
    listings: HashMap<i64, Listing>,
}

fn new_bar(t: DateTime<Utc>, price: f64, volume: Option<f64>, product: &str) -> Bar {
    Bar { open_time: t, open: price, high: price, low: price, close: price, volume, origin: BarOrigin::Built, product: product.to_string() }
}

impl Listing {
    /// Close the open minute; the bar to store when it was whole and from trades.
    fn close(&mut self) -> Option<Bar> {
        let m = self.minute.as_mut().filter(|m| !m.closed)?;
        m.closed = true;
        (m.from_trades && m.whole).then(|| m.bar.clone())
    }

    /// Ready the minute `t` falls in: `Err` when it is older than the one
    /// open (or the one just closed), else what closing the previous one stores.
    fn roll(&mut self, t: DateTime<Utc>) -> Result<Option<Bar>, ()> {
        let Some(m) = &self.minute else { return Ok(None) };
        if t < m.bar.open_time || (t == m.bar.open_time && m.closed) {
            return Err(());
        }
        if t == m.bar.open_time {
            return Ok(None);
        }
        let store = self.close();
        self.minute = None;
        Ok(store)
    }

    /// A source other than `product` ranked better than `rank` streams trades.
    fn better_streaming(&self, product: &str, rank: usize, minute: DateTime<Utc>) -> bool {
        self.sources.iter().any(|(p, s)| p != product && s.rank < rank && s.active(minute))
    }

    /// Any ranked source streams trades.
    fn trades_streaming(&self, minute: DateTime<Utc>) -> bool {
        self.sources.values().any(|s| s.active(minute))
    }
}

impl Builder {
    fn listing(&mut self, id: i64, since: DateTime<Utc>) -> &mut Listing {
        let l = self.listings.entry(id).or_insert(Listing { since, minute: None, sources: HashMap::new() });
        // A newer run of watchers: the hub tapped nothing in between, so the
        // open minute is not whole.
        if since > l.since {
            l.since = since;
            if let Some(m) = l.minute.as_mut().filter(|m| since > m.bar.open_time) {
                m.whole = false;
            }
        }
        l
    }

    /// A print of a listing watched since `since`.
    pub fn trade(&mut self, t: &Trade, since: DateTime<Utc>, rank: Option<usize>) -> Step {
        let Some(rank) = rank else { return Step::default() };
        let minute = bucket_start(BarSize::M1, t.ts);
        let l = self.listing(t.instrument_id, since);
        if l.better_streaming(t.source_code, rank, minute) {
            return Step::default();
        }
        let source = l.sources.entry(t.source_code.to_string()).or_default();
        source.rank = rank;
        source.last_print = source.last_print.max(Some(minute));
        let open_at = source.signalled.then_some(source.open_at).flatten();
        let Ok(store) = l.roll(minute) else { return Step::default() };
        let bar = match &mut l.minute {
            Some(m) if m.from_trades && m.bar.product == t.source_code => {
                m.bar.high = m.bar.high.max(t.price);
                m.bar.low = m.bar.low.min(t.price);
                m.bar.close = t.price;
                m.bar.volume = Some(m.bar.volume.unwrap_or(0.0) + t.size);
                m.bar.clone()
            }
            // Trades win over lasts, and a better source over a worse one:
            // the minute's first prints may be missing, so it is shown from
            // here on, never stored.
            Some(m) => {
                *m = Minute { bar: new_bar(minute, t.price, Some(t.size), t.source_code), rank, from_trades: true, whole: false, closed: false };
                m.bar.clone()
            }
            None => {
                // Only a stream known open since the minute began gives a
                // whole minute; a source that never signals is shown, not stored.
                let whole = l.since <= minute && open_at.is_some_and(|o| o <= minute);
                let m = l.minute.insert(Minute { bar: new_bar(minute, t.price, Some(t.size), t.source_code), rank, from_trades: true, whole, closed: false });
                m.bar.clone()
            }
        };
        Step { update: Some(bar), store }
    }

    /// A feed's trade stream for a listing opened or closed: a gap inside
    /// the open minute spoils it.
    pub fn stream(&mut self, s: &TradeStream, since: DateTime<Utc>, rank: Option<usize>) {
        let Some(rank) = rank else { return };
        let l = self.listing(s.instrument_id, since);
        let source = l.sources.entry(s.source_code.to_string()).or_default();
        source.rank = rank;
        source.signalled = true;
        if s.open {
            source.open_at = Some(s.ts);
        } else {
            source.open_at = None;
            source.last_print = None;
        }
        if let Some(m) = l.minute.as_mut().filter(|m| m.from_trades && m.bar.product == s.source_code && !m.closed) {
            if !s.open || s.ts > m.bar.open_time {
                m.whole = false;
            }
        }
    }

    /// A quote's last price: builds the bar only while no ranked source
    /// streams trades for the listing.
    pub fn last(&mut self, id: i64, price: f64, ts: DateTime<Utc>, product: &str, since: DateTime<Utc>, rank: Option<usize>) -> Step {
        let Some(rank) = rank else { return Step::default() };
        let minute = bucket_start(BarSize::M1, ts);
        let l = self.listing(id, since);
        if l.trades_streaming(minute) {
            return Step::default();
        }
        let Ok(store) = l.roll(minute) else { return Step::default() };
        let bar = match &mut l.minute {
            Some(m) if m.bar.product == product => {
                if m.bar.close == price && m.bar.high >= price && m.bar.low <= price {
                    return Step { update: None, store };
                }
                m.bar.high = m.bar.high.max(price);
                m.bar.low = m.bar.low.min(price);
                m.bar.close = price;
                m.bar.clone()
            }
            // A better-ranked source's lasts take the minute over.
            Some(m) if rank < m.rank => {
                *m = Minute { bar: new_bar(minute, price, None, product), rank, from_trades: false, whole: false, closed: false };
                m.bar.clone()
            }
            Some(_) => return Step { update: None, store },
            None => {
                let m = l.minute.insert(Minute { bar: new_bar(minute, price, None, product), rank, from_trades: false, whole: false, closed: false });
                m.bar.clone()
            }
        };
        Step { update: Some(bar), store }
    }

    /// Close every minute that ended more than [`CLOSE_GRACE`] before `now`;
    /// those to store.
    pub fn close_due(&mut self, now: DateTime<Utc>) -> Vec<(i64, Bar)> {
        let mut out = Vec::new();
        for (id, l) in &mut self.listings {
            let due = l.minute.as_ref().is_some_and(|m| !m.closed && m.bar.open_time + Duration::minutes(1) + CLOSE_GRACE <= now);
            if due {
                if let Some(bar) = l.close() {
                    out.push((*id, bar));
                }
            }
        }
        out
    }

    /// Nobody watches `id` any more: its minute goes, stored only if it had
    /// already ended.
    pub fn forget(&mut self, id: i64, now: DateTime<Utc>) -> Option<Bar> {
        let mut l = self.listings.remove(&id)?;
        if l.minute.as_ref().is_some_and(|m| m.bar.open_time + Duration::minutes(1) <= now) {
            l.close()
        } else {
            None
        }
    }

    /// The tap dropped events (of any listing): open minutes are no longer
    /// whole, and nothing before `now` counts as seen.
    pub fn lagged(&mut self, now: DateTime<Utc>) {
        for l in self.listings.values_mut() {
            l.since = l.since.max(now);
            if let Some(m) = &mut l.minute {
                m.whole = false;
            }
        }
    }

    #[allow(dead_code)] // read by the market stream socket
    pub fn current(&self, id: i64) -> Option<Bar> {
        self.listings.get(&id)?.minute.as_ref().map(|m| m.bar.clone())
    }

    fn ids(&self) -> Vec<i64> {
        self.listings.keys().copied().collect()
    }
}

/// How long a listing whose venue lookup failed waits before it is asked again.
const VENUE_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// Each listing's venue, looked up once: a listing with no row is
/// remembered as such, and a failed lookup is not retried before
/// [`VENUE_RETRY`], so the tap loop never queries per event.
#[derive(Default)]
pub(crate) struct Venues {
    known: HashMap<i64, Option<String>>,
    failed: HashMap<i64, std::time::Instant>,
    /// Database lookups made.
    pub lookups: usize,
}

impl Venues {
    pub async fn venue(&mut self, pool: &PgPool, id: i64) -> Option<String> {
        if let Some(v) = self.known.get(&id) {
            return v.clone();
        }
        if self.failed.get(&id).is_some_and(|t| t.elapsed() < VENUE_RETRY) {
            return None;
        }
        self.lookups += 1;
        match sqlx::query_scalar::<_, String>("SELECT venue FROM instrument WHERE id = $1").bind(id).fetch_optional(pool).await {
            Ok(v) => {
                self.failed.remove(&id);
                self.known.insert(id, v.clone());
                v
            }
            Err(e) => {
                warn!(instrument = id, error = %e, "live bars: could not read the listing's venue");
                self.failed.insert(id, std::time::Instant::now());
                None
            }
        }
    }
}

/// How long the data plans' entitlements are used before they are read again.
const ENTITLEMENTS_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// The data plans' entitlements, read at most every [`ENTITLEMENTS_TTL`]; a
/// failed read keeps the last (nothing known at first: every product allowed).
#[derive(Default)]
pub(crate) struct Entitlements {
    read_at: Option<std::time::Instant>,
    levels: HashMap<(String, String), crate::data_plans::Evidence>,
    /// Database reads made.
    pub reads: usize,
}

impl Entitlements {
    /// Whether the data plan rules `product` out for `venue` (no data, or
    /// another market's), as for bar history and the market stream.
    pub async fn unentitled(&mut self, pool: &PgPool, product: &str, venue: &str) -> bool {
        if self.read_at.is_none_or(|t| t.elapsed() >= ENTITLEMENTS_TTL) {
            self.read_at = Some(std::time::Instant::now());
            self.reads += 1;
            match crate::data_plans::entitlements(pool).await {
                Ok(levels) => self.levels = levels,
                Err(e) => warn!(error = %e, "live bars: could not read data plans; keeping the last"),
            }
        }
        crate::data_plans::unentitled(self.levels.get(&(product.to_string(), venue.to_string())).map(|e| e.level))
    }
}

struct Shared {
    builder: Mutex<Builder>,
    updates: Mutex<HashMap<i64, broadcast::Sender<Bar>>>,
    /// Closed minutes written (or refused) by the store.
    stores: AtomicU64,
}

/// The live bar builder: [`LiveBars::spawn`] once, then ask for a listing's
/// [`LiveBars::current`] bar or [`LiveBars::subscribe`] to its updates.
#[derive(Clone)]
pub struct LiveBars {
    hub: LiveHub,
    pool: Option<PgPool>,
    /// Which products serve a listing's venue, in Data feeds order.
    policy: PolicyHandle,
    shared: Arc<Shared>,
}

impl LiveBars {
    /// On `hub`'s tap, taking each listing's venue from `pool` and its
    /// products' ranks from `policy`; closed trade-built minutes go to `pool`
    /// (none: no venue known, nothing built).
    pub fn new(hub: LiveHub, pool: Option<PgPool>, policy: PolicyHandle) -> Self {
        let shared = Shared { builder: Mutex::default(), updates: Mutex::default(), stores: AtomicU64::new(0) };
        Self { hub, pool, policy, shared: Arc::new(shared) }
    }

    /// `product`'s rank for the listing's venue; `None` when it does not
    /// serve it (unlisted, disabled, another market, or ruled out by the data
    /// plan) or the venue is unknown.
    async fn rank(&self, venues: &mut Venues, ents: &mut Entitlements, id: i64, product: &str) -> Option<usize> {
        let pool = self.pool.as_ref()?;
        let venue = venues.venue(pool, id).await?;
        let rank = self.policy.current().rank(&venue, product)?;
        (!ents.unentitled(pool, product, &venue).await).then_some(rank)
    }

    /// The listing's live 1m bar, if it has one (watched and priced).
    #[allow(dead_code)] // read by the market stream socket
    pub fn current(&self, instrument_id: i64) -> Option<Bar> {
        self.shared.builder.lock().unwrap().current(instrument_id)
    }

    /// Every change to the listing's live bar from now on.
    #[allow(dead_code)] // read by the market stream socket
    pub fn subscribe(&self, instrument_id: i64) -> broadcast::Receiver<Bar> {
        let mut updates = self.shared.updates.lock().unwrap();
        updates.entry(instrument_id).or_insert_with(|| broadcast::channel(UPDATES_CAPACITY).0).subscribe()
    }

    /// Listings with an update channel.
    #[cfg(test)]
    pub fn channels(&self) -> usize {
        self.shared.updates.lock().unwrap().len()
    }

    /// Closed minutes the store has handled.
    #[cfg(test)]
    pub fn stores(&self) -> u64 {
        self.shared.stores.load(Ordering::Relaxed)
    }

    /// Build bars from the hub's tap for the life of the process.
    pub fn spawn(&self) {
        let (store_tx, store_rx) = mpsc::unbounded_channel();
        tokio::spawn(store(self.pool.clone(), store_rx, self.shared.clone()));
        // Tapped here, not in the task: nothing sent after `spawn` returns is missed.
        let (tap, watched) = (self.hub.tap(), self.hub.watched());
        tokio::spawn(self.clone().run(tap, watched, store_tx));
    }

    fn publish(&self, id: i64, step: Step, store_tx: &mpsc::UnboundedSender<(i64, Bar)>) {
        if let Some(bar) = step.store {
            let _ = store_tx.send((id, bar));
        }
        if let Some(bar) = step.update {
            if let Some(tx) = self.shared.updates.lock().unwrap().get(&id) {
                let _ = tx.send(bar);
            }
        }
    }

    async fn run(self, mut tap: broadcast::Receiver<Tapped>, mut watched: tokio::sync::watch::Receiver<dataprovider::Watched>, store_tx: mpsc::UnboundedSender<(i64, Bar)>) {
        let mut check = tokio::time::interval(CLOSE_CHECK);
        let mut venues = Venues::default();
        let mut ents = Entitlements::default();
        loop {
            tokio::select! {
                r = tap.recv() => {
                    let (id, product, event) = match r {
                        Ok(Tapped::Event(MarketEvent::Book(_))) => continue,
                        Ok(Tapped::Event(e @ (MarketEvent::Trade(_) | MarketEvent::TradeStream(_)))) => {
                            let product = match &e {
                                MarketEvent::Trade(t) => t.source_code,
                                MarketEvent::TradeStream(s) => s.source_code,
                                MarketEvent::Book(_) => unreachable!(),
                            };
                            (e.instrument_id(), product, Tapped::Event(e))
                        }
                        Ok(last @ Tapped::Last { instrument_id, source_code, .. }) => (instrument_id, source_code, last),
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "live bars: fell behind the market data hub; open minutes not stored");
                            self.shared.builder.lock().unwrap().lagged(Utc::now());
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    };
                    // Unwatched meanwhile: nothing to build.
                    if !watched.borrow().contains_key(&id) {
                        continue;
                    }
                    let rank = self.rank(&mut venues, &mut ents, id, product).await;
                    let Some(since) = watched.borrow().get(&id).map(|w| w.since) else { continue };
                    let step = {
                        let mut b = self.shared.builder.lock().unwrap();
                        match event {
                            Tapped::Event(MarketEvent::Trade(t)) => b.trade(&t, since, rank),
                            Tapped::Event(MarketEvent::TradeStream(s)) => {
                                b.stream(&s, since, rank);
                                continue;
                            }
                            Tapped::Last { instrument_id, price, ts, source_code } => b.last(instrument_id, price, ts, source_code, since, rank),
                            Tapped::Event(MarketEvent::Book(_)) => continue,
                        }
                    };
                    self.publish(id, step, &store_tx);
                }
                r = watched.changed() => {
                    if r.is_err() {
                        return;
                    }
                    let now: Vec<i64> = watched.borrow_and_update().keys().copied().collect();
                    let mut b = self.shared.builder.lock().unwrap();
                    for id in b.ids().into_iter().filter(|id| !now.contains(id)) {
                        if let Some(bar) = b.forget(id, Utc::now()) {
                            let _ = store_tx.send((id, bar));
                        }
                    }
                    // Also listings viewed but never priced (no builder entry):
                    // an unwatched listing nobody subscribes to any more goes.
                    self.shared.updates.lock().unwrap().retain(|id, tx| now.contains(id) || tx.receiver_count() > 0);
                }
                _ = check.tick() => {
                    let closed = self.shared.builder.lock().unwrap().close_due(Utc::now());
                    for (id, bar) in closed {
                        let _ = store_tx.send((id, bar));
                    }
                }
            }
        }
    }
}

/// Write closed minutes in order; a failure is logged and the minute dropped
/// (the venue's history fills it later).
async fn store(pool: Option<PgPool>, mut rx: mpsc::UnboundedReceiver<(i64, Bar)>, shared: Arc<Shared>) {
    while let Some((id, bar)) = rx.recv().await {
        if let Some(pool) = &pool {
            if let Err(e) = crate::bar_store::upsert(pool, id, BarTier::M1, std::slice::from_ref(&bar)).await {
                warn!(instrument = id, error = %e, "live bars: could not store a built minute");
            }
        }
        shared.stores.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::TimeZone;
    use dataprovider::{MarketEvent, Quote, Trade, TradeStream};
    use gateway::md::bars::{bucket_start, BarOrigin, BarSize, BarTier};

    use super::*;

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, h, m, s).unwrap()
    }

    /// `source`'s trade stream for `id` signalled open at 09:00.
    fn streaming(b: &mut Builder, id: i64, source: &'static str, rank: usize) {
        b.stream(&TradeStream { instrument_id: id, source_code: source, open: true, ts: at(9, 0, 0) }, at(9, 0, 0), Some(rank));
    }

    fn trade(id: i64, price: f64, size: f64, ts: DateTime<Utc>) -> Trade {
        Trade { instrument_id: id, price, size, aggressor: None, ts, source_code: "IBKR_TWS" }
    }

    /// Two prints in 10:00 and one in 10:01: the 10:00 bar closes with its
    /// OHLC and summed volume, built from the trades' product.
    #[test]
    fn trades_build_the_minute_and_close_it() {
        let mut b = Builder::default();
        streaming(&mut b, 1, "IBKR_TWS", 0);
        let since = at(9, 0, 0);
        assert_eq!(b.trade(&trade(1, 10.0, 2.0, at(10, 0, 5)), since, Some(0)).store, None);
        b.trade(&trade(1, 12.0, 1.0, at(10, 0, 30)), since, Some(0));
        b.trade(&trade(1, 9.0, 4.0, at(10, 0, 40)), since, Some(0));
        let step = b.trade(&trade(1, 11.0, 3.0, at(10, 1, 2)), since, Some(0));
        let stored = step.store.expect("10:00 closes");
        assert_eq!(
            stored,
            Bar { open_time: at(10, 0, 0), open: 10.0, high: 12.0, low: 9.0, close: 9.0, volume: Some(7.0), origin: BarOrigin::Built, product: "IBKR_TWS".into() }
        );
        let cur = step.update.expect("10:01 starts");
        assert_eq!((cur.open_time, cur.open, cur.volume), (at(10, 1, 0), 11.0, Some(3.0)));
        assert_eq!(b.current(1), Some(cur));
    }

    /// A minute that began before anyone watched misses its first prints:
    /// shown, not stored.
    #[test]
    fn a_minute_watched_only_in_part_is_not_stored() {
        let mut b = Builder::default();
        streaming(&mut b, 1, "IBKR_TWS", 0);
        let since = at(10, 0, 20);
        b.trade(&trade(1, 10.0, 1.0, at(10, 0, 30)), since, Some(0));
        assert_eq!(b.trade(&trade(1, 10.0, 1.0, at(10, 1, 0)), since, Some(0)).store, None);
        assert!(b.trade(&trade(1, 10.0, 1.0, at(10, 2, 0)), since, Some(0)).store.is_some(), "10:01 was watched whole");
    }

    /// Lasts build a bar without volume that is never stored; a print in the
    /// minute takes over (trades win) and lasts stop while trades flow.
    #[test]
    fn lasts_build_unstored_bars_until_trades_win() {
        let mut b = Builder::default();
        let since = at(9, 0, 0);
        let up = b.last(1, 10.0, at(10, 0, 1), "IBKR_TWS", since, Some(0)).update.unwrap();
        assert_eq!((up.open, up.volume, up.origin), (10.0, None, BarOrigin::Built));
        b.last(1, 11.0, at(10, 0, 2), "IBKR_TWS", since, Some(0));
        assert_eq!(b.current(1).unwrap().high, 11.0);
        // a later minute closes the last-built one: nothing to store
        assert_eq!(b.last(1, 11.5, at(10, 1, 0), "IBKR_TWS", since, Some(0)).store, None);
        // a print in 10:01 replaces the last-built bar
        let up = b.trade(&trade(1, 12.0, 5.0, at(10, 1, 10)), since, Some(0)).update.unwrap();
        assert_eq!((up.open, up.high, up.low, up.volume), (12.0, 12.0, 12.0, Some(5.0)));
        // lasts no longer move it, nor start the next minute while trades flow
        assert!(b.last(1, 20.0, at(10, 1, 20), "IBKR_TWS", since, Some(0)).update.is_none());
        assert!(b.last(1, 20.0, at(10, 2, 1), "IBKR_TWS", since, Some(0)).update.is_none());
        assert_eq!(b.current(1).unwrap().high, 12.0);
        // 10:01 started on lasts: not whole from trades, not stored
        assert_eq!(b.trade(&trade(1, 12.0, 1.0, at(10, 2, 5)), since, Some(0)).store, None);
    }

    #[test]
    fn a_minute_closes_on_the_clock_after_a_grace() {
        let mut b = Builder::default();
        streaming(&mut b, 1, "IBKR_TWS", 0);
        b.trade(&trade(1, 10.0, 1.0, at(10, 0, 30)), at(9, 0, 0), Some(0));
        assert!(b.close_due(at(10, 1, 0)).is_empty(), "late prints get a grace");
        let closed = b.close_due(at(10, 1, 5));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].0, 1);
        assert!(b.close_due(at(10, 2, 0)).is_empty(), "closed once");
        // a late print for the closed minute changes nothing
        assert!(b.trade(&trade(1, 99.0, 1.0, at(10, 0, 59)), at(9, 0, 0), Some(0)).update.is_none());
    }

    #[test]
    fn a_lag_makes_the_open_minute_unstorable() {
        let mut b = Builder::default();
        streaming(&mut b, 1, "IBKR_TWS", 0);
        b.trade(&trade(1, 10.0, 1.0, at(10, 0, 30)), at(9, 0, 0), Some(0));
        b.lagged(at(10, 0, 40));
        assert_eq!(b.trade(&trade(1, 10.0, 1.0, at(10, 1, 0)), at(9, 0, 0), Some(0)).store, None);
    }

    fn print(id: i64, source: &'static str, price: f64, size: f64, ts: DateTime<Utc>) -> Trade {
        Trade { instrument_id: id, price, size, aggressor: None, ts, source_code: source }
    }

    /// The venue's better-ranked source takes a minute over (not stored) and
    /// shuts a lower one out while it streams; an unranked source is ignored.
    #[test]
    fn lower_ranked_source_never_builds_stored_bars() {
        let mut b = Builder::default();
        streaming(&mut b, 1, "LOW", 1);
        let since = at(9, 0, 0);
        b.trade(&print(1, "LOW", 10.0, 1.0, at(10, 0, 5)), since, Some(1));
        streaming(&mut b, 1, "HIGH", 0);
        let up = b.trade(&print(1, "HIGH", 11.0, 2.0, at(10, 0, 10)), since, Some(0)).update.unwrap();
        assert_eq!((up.product.as_str(), up.open, up.volume), ("HIGH", 11.0, Some(2.0)));
        assert_eq!(b.trade(&print(1, "LOW", 50.0, 1.0, at(10, 0, 20)), since, Some(1)), Step::default());
        assert_eq!(b.trade(&print(1, "LOW", 50.0, 1.0, at(10, 1, 5)), since, Some(1)), Step::default(), "HIGH still streams");
        let step = b.trade(&print(1, "HIGH", 12.0, 3.0, at(10, 1, 10)), since, Some(0));
        assert_eq!(step.store, None, "10:00 was taken over mid-minute");
        let step = b.trade(&print(1, "HIGH", 12.5, 1.0, at(10, 2, 0)), since, Some(0));
        let stored = step.store.expect("10:01 whole from HIGH");
        assert_eq!((stored.product.as_str(), stored.volume), ("HIGH", Some(3.0)));
        assert_eq!(b.trade(&print(1, "NOPE", 99.0, 1.0, at(10, 2, 30)), since, None), Step::default());
        assert_eq!(b.current(1).unwrap().high, 12.5);
        // a better source's lasts take over a last-built minute; unranked lasts never count
        let mut b = Builder::default();
        b.last(2, 10.0, at(10, 0, 1), "LOW", since, Some(1));
        assert!(b.last(2, 11.0, at(10, 0, 2), "NOPE", since, None).update.is_none());
        let up = b.last(2, 10.5, at(10, 0, 3), "HIGH", since, Some(0)).update.unwrap();
        assert_eq!((up.product.as_str(), up.open), ("HIGH", 10.5));
        assert!(b.last(2, 9.0, at(10, 0, 4), "LOW", since, Some(1)).update.is_none());
    }

    /// A stream that opens mid-minute, or closes and reopens within one,
    /// leaves that minute unstored; minutes it streamed whole are stored.
    #[test]
    fn stream_opened_mid_minute_is_not_stored() {
        let mut b = Builder::default();
        let since = at(9, 0, 0);
        let signal = |b: &mut Builder, open, ts| b.stream(&TradeStream { instrument_id: 1, source_code: "IBKR_TWS", open, ts }, since, Some(0));
        signal(&mut b, true, at(10, 0, 20));
        b.trade(&trade(1, 10.0, 1.0, at(10, 0, 30)), since, Some(0));
        assert_eq!(b.trade(&trade(1, 10.0, 1.0, at(10, 1, 5)), since, Some(0)).store, None);
        assert!(b.trade(&trade(1, 10.0, 1.0, at(10, 2, 0)), since, Some(0)).store.is_some(), "10:01 streamed whole");
        signal(&mut b, false, at(10, 2, 30));
        signal(&mut b, true, at(10, 2, 40));
        b.trade(&trade(1, 10.0, 1.0, at(10, 2, 50)), since, Some(0));
        assert_eq!(b.trade(&trade(1, 10.0, 1.0, at(10, 3, 1)), since, Some(0)).store, None, "10:02 had a gap");
        // an open stream with no prints yet still shuts a lower source out
        assert_eq!(b.trade(&print(1, "LOW", 1.0, 1.0, at(10, 9, 0)), since, Some(1)), Step::default());
    }

    /// Unwatched and watched again within the minute: the hub tapped nothing
    /// in between, so the minute is not whole.
    #[test]
    fn rewatch_within_minute_is_not_stored() {
        let mut b = Builder::default();
        streaming(&mut b, 1, "IBKR_TWS", 0);
        b.trade(&trade(1, 10.0, 1.0, at(10, 0, 10)), at(9, 0, 0), Some(0));
        b.trade(&trade(1, 11.0, 1.0, at(10, 0, 50)), at(10, 0, 30), Some(0));
        assert_eq!(b.trade(&trade(1, 10.0, 1.0, at(10, 1, 1)), at(10, 0, 30), Some(0)).store, None);
        assert!(b.trade(&trade(1, 10.0, 1.0, at(10, 2, 0)), at(10, 0, 30), Some(0)).store.is_some());
    }

    /// A source that never signalled its stream open (e.g. a feed that
    /// cannot tell when its prints start) builds live bars, never stored ones.
    #[test]
    fn unsignalled_source_never_stores() {
        let mut b = Builder::default();
        let since = at(9, 0, 0);
        for m in 0..3 {
            let step = b.trade(&trade(1, 10.0, 1.0, at(10, m, 5)), since, Some(0));
            assert!(step.update.is_some());
            assert_eq!(step.store, None);
        }
        assert!(b.close_due(at(10, 5, 0)).is_empty());
    }

    /// No venue row is remembered; a failing database is not asked again
    /// before the back-off.
    #[tokio::test]
    async fn venue_lookups_back_off_on_errors() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let mut v = Venues::default();
        assert_eq!(v.venue(&pool, 1).await, None);
        assert_eq!(v.venue(&pool, 1).await, None);
        assert_eq!(v.lookups, 1, "backed off");
    }

    /// A listing viewed but never priced (no bar built) loses its update
    /// channel once unwatched with no subscriber left.
    #[tokio::test]
    async fn unwatched_never_priced_listing_frees_its_channel() {
        let hub = LiveHub::new();
        let bars = LiveBars::new(hub.clone(), None, crate::mark_router::PolicyHandle::new());
        bars.spawn();
        let w = hub.watch(41);
        let rx = bars.subscribe(41);
        let _other = hub.watch(42);
        let _rx42 = bars.subscribe(42);
        assert_eq!(bars.channels(), 2);
        drop(rx);
        drop(w);
        for _ in 0..100 {
            if bars.channels() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(bars.channels(), 1, "41 freed, 42 still watched");
    }

    // ---- against the database ----

    static DB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn isolated_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("connect isolated test database")
    }

    async fn instrument(pool: &PgPool) -> i64 {
        let symbol = format!("L{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
             VALUES ($1, 'XNAS', $1, 'EQUITY', 'SPOT', 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
        )
        .bind(&symbol)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// IBKR_TWS first for XNAS, then LOWER; nothing else.
    fn policy() -> crate::mark_router::PolicyHandle {
        let p = crate::mark_router::PolicyHandle::new();
        p.set(crate::venue_sources::VenuePolicy::from_rows(&[("XNAS", "IBKR_TWS", 0, true), ("XNAS", "LOWER", 1, true), ("XNAS", "OFF", 2, false)]));
        p
    }

    /// The minute after now: watched whole once watching starts now.
    fn next_minute() -> DateTime<Utc> {
        bucket_start(BarSize::M1, Utc::now()) + chrono::Duration::minutes(1)
    }

    async fn stored(pool: &PgPool, id: i64, t: DateTime<Utc>) -> Vec<Bar> {
        crate::bar_store::range(pool, id, BarTier::M1, t, t + chrono::Duration::minutes(1)).await.unwrap()
    }

    /// Wait until `bars` has stored `n` bars.
    async fn until_stored(bars: &LiveBars, n: u64) {
        for _ in 0..300 {
            if bars.stores() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("only {} stores", bars.stores());
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn venue_lookups_cache_hits_and_misses() {
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let mut v = Venues::default();
        assert_eq!(v.venue(&pool, id).await.as_deref(), Some("XNAS"));
        assert_eq!(v.venue(&pool, id).await.as_deref(), Some("XNAS"));
        assert_eq!(v.venue(&pool, -7).await, None);
        assert_eq!(v.venue(&pool, -7).await, None);
        assert_eq!(v.lookups, 2, "one per listing");
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn trades_build_and_store_the_minute() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let hub = LiveHub::new();
        let bars = LiveBars::new(hub.clone(), Some(pool.clone()), policy());
        bars.spawn();
        let mut updates = bars.subscribe(id);
        let _w = hub.watch(id);
        let m = next_minute();
        let sink = hub.sink();
        sink.send(MarketEvent::TradeStream(TradeStream { instrument_id: id, source_code: "IBKR_TWS", open: true, ts: Utc::now() }));
        let s = chrono::Duration::seconds;
        sink.send(MarketEvent::Trade(trade(id, 10.0, 2.0, m + s(10))));
        sink.send(MarketEvent::Trade(trade(id, 12.0, 3.0, m + s(20))));
        // a lower-ranked, a disabled and an unlisted source change nothing
        for source in ["LOWER", "OFF", "NOPE"] {
            sink.send(MarketEvent::Trade(print(id, source, 99.0, 9.0, m + s(30))));
        }
        sink.send(MarketEvent::Trade(trade(id, 11.0, 1.0, m + s(65))));
        until_stored(&bars, 1).await;
        let got = stored(&pool, id, m).await;
        assert_eq!(
            got,
            vec![Bar { open_time: m, open: 10.0, high: 12.0, low: 10.0, close: 12.0, volume: Some(5.0), origin: BarOrigin::Built, product: "IBKR_TWS".into() }]
        );
        assert!(stored(&pool, id, m + chrono::Duration::minutes(1)).await.is_empty(), "the open minute is not stored");
        let mut last = None;
        while let Ok(b) = updates.try_recv() {
            last = Some(b);
        }
        assert_eq!(last.map(|b| (b.open_time, b.open)), Some((m + chrono::Duration::minutes(1), 11.0)));
        assert_eq!(bars.current(id).map(|b| b.volume), Some(Some(1.0)));
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn last_only_bars_are_never_stored() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let hub = LiveHub::new();
        let bars = LiveBars::new(hub.clone(), Some(pool.clone()), policy());
        bars.spawn();
        let mut updates = bars.subscribe(id);
        let _w = hub.watch(id);
        let m = next_minute();
        let q = |last: f64, ts| Quote { instrument_id: id, bid: 0.0, ask: 0.0, bid_size: 0, ask_size: 0, ts_recv: ts, source_code: "IBKR_TWS", last: Some(last), delayed: false };
        let s = chrono::Duration::seconds;
        hub.tee_quote(&q(10.0, m + s(1)));
        hub.tee_quote(&q(10.5, m + s(30)));
        hub.tee_quote(&q(10.2, m + s(61)));
        let first = tokio::time::timeout(Duration::from_secs(1), updates.recv()).await.unwrap().unwrap();
        assert_eq!((first.open_time, first.open, first.volume, first.origin), (m, 10.0, None, BarOrigin::Built));
        for _ in 0..100 {
            if bars.current(id).is_some_and(|b| b.open_time > m) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(bars.current(id).map(|b| (b.open_time, b.close)), Some((m + s(60), 10.2)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(bars.stores(), 0);
        assert!(stored(&pool, id, m).await.is_empty());
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn built_bar_does_not_replace_stored_venue_bar() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let m = next_minute();
        let venue = Bar { open_time: m, open: 1.0, high: 2.0, low: 0.5, close: 1.5, volume: Some(100.0), origin: BarOrigin::Venue, product: "DATABENTO".into() };
        crate::bar_store::upsert(&pool, id, BarTier::M1, std::slice::from_ref(&venue)).await.unwrap();
        let hub = LiveHub::new();
        let bars = LiveBars::new(hub.clone(), Some(pool.clone()), policy());
        bars.spawn();
        let _w = hub.watch(id);
        let sink = hub.sink();
        sink.send(MarketEvent::TradeStream(TradeStream { instrument_id: id, source_code: "IBKR_TWS", open: true, ts: Utc::now() }));
        let s = chrono::Duration::seconds;
        sink.send(MarketEvent::Trade(trade(id, 10.0, 2.0, m + s(10))));
        sink.send(MarketEvent::Trade(trade(id, 11.0, 1.0, m + s(65))));
        until_stored(&bars, 1).await;
        assert_eq!(stored(&pool, id, m).await, vec![venue]);
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }

    /// A product the data plan rules out builds no live bar, as for history
    /// and the stream; one with no known entitlement still does.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn unentitled_product_builds_no_bar() {
        let _g = DB.lock().await;
        let pool = isolated_pool().await;
        let id = instrument(&pool).await;
        let conn = format!("LIVEB-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $1, 'PAPER', 'ACTIVE')").bind(&conn).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO connection_entitlement (connection_code, product, venue, level, source, reason, checked_at) \
             VALUES ($1, 'IBKR_TWS', 'XNAS', 'none', 'observed', 'test', now())",
        )
        .bind(&conn)
        .execute(&pool)
        .await
        .unwrap();
        let hub = LiveHub::new();
        let bars = LiveBars::new(hub.clone(), Some(pool.clone()), policy());
        bars.spawn();
        let mut updates = bars.subscribe(id);
        let _w = hub.watch(id);
        let m = next_minute();
        let sink = hub.sink();
        let s = chrono::Duration::seconds;
        sink.send(MarketEvent::Trade(trade(id, 10.0, 2.0, m + s(10))));
        sink.send(MarketEvent::Trade(print(id, "LOWER", 20.0, 1.0, m + s(20))));
        let first = tokio::time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap().unwrap();
        assert_eq!((first.product.as_str(), first.open), ("LOWER", 20.0), "IBKR (no data on its plan) is skipped");
        sqlx::query("DELETE FROM broker_connection WHERE code = $1").bind(&conn).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
    }
}
