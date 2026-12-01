//! Live trades and order books per listing, fanned out to whoever watches.
//!
//! Feeds push [`MarketEvent`]s through a [`LiveSink`]; the hub keeps the latest
//! book per listing (so a new watcher starts with a picture, not a blank) and
//! broadcasts to watchers. Nothing here can block a feed: the sink takes a short
//! std lock and `broadcast::send` never waits, so a slow watcher lags and skips.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, Utc};
use dataprovider::{BookSnapshot, LiveSink, MarketEvent, Quote, Watched, Watching};
use tokio::sync::{broadcast, watch};

use crate::md::products::products;

const WATCH_CAPACITY: usize = 256;
/// Events of every watched listing, for the live bar builder: deep enough for
/// bursts across many listings at once.
const TAP_CAPACITY: usize = 4096;

#[derive(Default)]
struct Slot {
    tx: Option<broadcast::Sender<MarketEvent>>,
    book: Option<BookSnapshot>,
    /// Open [`Watch`]es of this listing.
    watchers: usize,
}

/// What the hub-wide [`LiveHub::tap`] carries: every event of a watched
/// listing, and each quote's last trade price (quotes do not flow as events).
#[derive(Debug, Clone, PartialEq)]
pub enum Tapped {
    Event(MarketEvent),
    Last { instrument_id: i64, price: f64, ts: DateTime<Utc>, source_code: &'static str },
}

struct Shared {
    slots: Mutex<State>,
    tap: broadcast::Sender<Tapped>,
    watched: watch::Sender<Watched>,
}

#[derive(Default)]
struct State {
    slots: HashMap<i64, Slot>,
    /// Counts watchers opened, ordering [`Watching::latest`].
    opened: u64,
}

#[derive(Clone)]
pub struct LiveHub(Arc<Shared>);

impl Default for LiveHub {
    fn default() -> Self {
        Self(Arc::new(Shared {
            slots: Mutex::default(),
            tap: broadcast::channel(TAP_CAPACITY).0,
            watched: watch::channel(Watched::new()).0,
        }))
    }
}

/// One watcher of a listing: its events (it derefs to the
/// `broadcast::Receiver`), counted in [`LiveHub::watchers`] until dropped.
pub struct Watch {
    rx: broadcast::Receiver<MarketEvent>,
    hub: LiveHub,
    instrument_id: i64,
}

impl std::ops::Deref for Watch {
    type Target = broadcast::Receiver<MarketEvent>;
    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

impl std::ops::DerefMut for Watch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rx
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut state = self.hub.0.slots.lock().unwrap();
        let Some(slot) = state.slots.get_mut(&self.instrument_id) else { return };
        slot.watchers = slot.watchers.saturating_sub(1);
        if slot.watchers == 0 {
            // Under the lock, so the watched set never runs behind the counts.
            self.hub.0.watched.send_if_modified(|w| w.remove(&self.instrument_id).is_some());
        }
    }
}

impl LiveHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Events for one listing from now on; lagging receivers skip. Counts as
    /// a watcher until dropped.
    pub fn watch(&self, instrument_id: i64) -> Watch {
        self.watch_with_book(instrument_id).0
    }

    /// [`LiveHub::watch`] plus the latest book, taken together: no book is
    /// both replayed and received, and none falls between the two.
    pub fn watch_with_book(&self, instrument_id: i64) -> (Watch, Option<BookSnapshot>) {
        let mut state = self.0.slots.lock().unwrap();
        state.opened += 1;
        let latest = state.opened;
        let slot = state.slots.entry(instrument_id).or_default();
        let rx = slot.tx.get_or_insert_with(|| broadcast::channel(WATCH_CAPACITY).0).subscribe();
        slot.watchers += 1;
        let book = slot.book.clone();
        self.0.watched.send_modify(|w| {
            let since = w.get(&instrument_id).map_or_else(Utc::now, |x| x.since);
            w.insert(instrument_id, Watching { since, latest });
        });
        (Watch { rx, hub: self.clone(), instrument_id }, book)
    }

    /// How many watchers a listing has.
    pub fn watchers(&self, instrument_id: i64) -> usize {
        self.0.slots.lock().unwrap().slots.get(&instrument_id).map_or(0, |s| s.watchers)
    }

    /// The watched listings, updated as watchers come and go.
    pub fn watched(&self) -> watch::Receiver<Watched> {
        self.0.watched.subscribe()
    }

    /// Every watched listing's events and quote lasts, from now on. Not a
    /// watcher: tapping counts toward no listing.
    pub fn tap(&self) -> broadcast::Receiver<Tapped> {
        self.0.tap.subscribe()
    }

    /// The latest book seen for a listing, for a new watcher.
    pub fn last_book(&self, instrument_id: i64) -> Option<BookSnapshot> {
        self.0.slots.lock().unwrap().slots.get(&instrument_id).and_then(|s| s.book.clone())
    }

    /// What feeds emit into; it tells them what is watched.
    pub fn sink(&self) -> LiveSink {
        let hub = self.clone();
        LiveSink::new(move |e| hub.publish(e)).with_watched(self.watched())
    }

    fn publish(&self, event: MarketEvent) {
        let id = match &event {
            MarketEvent::Trade(t) => t.instrument_id,
            MarketEvent::Book(b) => b.instrument_id,
        };
        let mut state = self.0.slots.lock().unwrap();
        let slot = state.slots.entry(id).or_default();
        if let MarketEvent::Book(b) = &event {
            slot.book = Some(b.clone());
        }
        if slot.watchers > 0 {
            // No receivers is fine; a full channel overwrites its oldest.
            let _ = self.0.tap.send(Tapped::Event(event.clone()));
        }
        if let Some(tx) = &slot.tx {
            let _ = tx.send(event);
        }
    }

    /// Derive a one-level book from a quote, for products that only carry top
    /// of book; tap a watched listing's last trade price.
    pub fn tee_quote(&self, q: &Quote) {
        static DEPTH: OnceLock<HashMap<&'static str, u8>> = OnceLock::new();
        if let Some(price) = q.last.filter(|p| p.is_finite() && *p > 0.0) {
            if self.watchers(q.instrument_id) > 0 {
                let _ = self.0.tap.send(Tapped::Last { instrument_id: q.instrument_id, price, ts: q.ts_recv, source_code: q.source_code });
            }
        }
        let depth = DEPTH.get_or_init(|| products().into_iter().map(|p| (p.code, p.depth)).collect());
        if depth.get(q.source_code) != Some(&1) || !(q.bid > 0.0 && q.ask > 0.0) {
            return;
        }
        self.publish(MarketEvent::Book(BookSnapshot {
            instrument_id: q.instrument_id,
            bids: vec![(q.bid, q.bid_size as f64)],
            asks: vec![(q.ask, q.ask_size as f64)],
            ts: q.ts_recv,
            source_code: q.source_code,
            delayed: q.delayed,
        }));
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use dataprovider::{BookSnapshot, MarketEvent, Quote};

    use super::*;

    fn book(id: i64, bid: f64) -> BookSnapshot {
        BookSnapshot { instrument_id: id, bids: vec![(bid, 1.0)], asks: vec![], ts: Utc::now(), source_code: "T", delayed: false }
    }

    #[tokio::test]
    async fn hub_replays_last_book_to_new_watcher() {
        let hub = LiveHub::new();
        let sink = hub.sink();
        sink.send(MarketEvent::Book(book(1, 10.0)));
        sink.send(MarketEvent::Book(book(1, 11.0)));
        assert_eq!(hub.last_book(1).unwrap().bids[0].0, 11.0);
        assert!(hub.last_book(2).is_none());
        let mut rx = hub.watch(1);
        sink.send(MarketEvent::Book(book(1, 12.0)));
        match rx.recv().await.unwrap() {
            MarketEvent::Book(b) => assert_eq!(b.bids[0].0, 12.0),
            e => panic!("{e:?}"),
        }
        assert_eq!(hub.last_book(1).unwrap().bids[0].0, 12.0);
    }

    #[test]
    fn a_full_watcher_never_blocks_the_sink() {
        let hub = LiveHub::new();
        let _rx = hub.watch(1);
        let sink = hub.sink();
        for i in 0..1000 {
            sink.send(MarketEvent::Book(book(1, i as f64)));
        }
    }

    fn quote(source: &'static str) -> Quote {
        Quote {
            instrument_id: 5,
            bid: 99.0,
            ask: 101.0,
            bid_size: 3,
            ask_size: 4,
            ts_recv: Utc::now(),
            source_code: source,
            last: None,
            delayed: true,
        }
    }

    #[test]
    fn quote_becomes_one_level_book_for_top_of_book_products() {
        let hub = LiveHub::new();
        hub.tee_quote(&quote("IBKR_TWS"));
        let b = hub.last_book(5).expect("one-level book");
        assert_eq!((b.bids, b.asks), (vec![(99.0, 3.0)], vec![(101.0, 4.0)]));
        assert!(b.delayed);
        assert_eq!(b.source_code, "IBKR_TWS");
    }

    #[tokio::test]
    async fn watchers_are_counted_and_dropping_one_is_announced() {
        let hub = LiveHub::new();
        let mut watched = hub.watched();
        assert_eq!(hub.watchers(1), 0);
        let a = hub.watch(1);
        let b = hub.watch(1);
        let c = hub.watch(2);
        assert_eq!((hub.watchers(1), hub.watchers(2)), (2, 1));
        let w = watched.borrow_and_update().clone();
        assert_eq!(w.keys().copied().collect::<Vec<_>>(), vec![1, 2]);
        assert!(w[&2].latest > w[&1].latest, "2 was opened last");
        drop(a);
        assert_eq!(hub.watchers(1), 1);
        drop(b);
        assert_eq!(hub.watchers(1), 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), watched.changed()).await.unwrap().unwrap();
        assert_eq!(watched.borrow().keys().copied().collect::<Vec<_>>(), vec![2]);
        drop(c);
        assert!(hub.watched().borrow().is_empty());
    }

    #[tokio::test]
    async fn the_sink_tells_feeds_what_is_watched() {
        let hub = LiveHub::new();
        let watched = hub.sink().watched().expect("the hub says what is watched");
        let _w = hub.watch(9);
        assert!(watched.borrow().contains_key(&9));
    }

    #[tokio::test]
    async fn watch_with_book_takes_the_book_and_the_stream_together() {
        let hub = LiveHub::new();
        let sink = hub.sink();
        sink.send(MarketEvent::Book(book(1, 10.0)));
        let (mut rx, last) = hub.watch_with_book(1);
        assert_eq!(last.unwrap().bids[0].0, 10.0);
        sink.send(MarketEvent::Book(book(1, 11.0)));
        match rx.recv().await.unwrap() {
            MarketEvent::Book(b) => assert_eq!(b.bids[0].0, 11.0),
            e => panic!("{e:?}"),
        }
        assert!(rx.try_recv().is_err(), "the replayed book is not sent again");
        assert_eq!(hub.watchers(1), 1);
    }

    #[tokio::test]
    async fn the_tap_carries_watched_listings_only_with_their_lasts() {
        let hub = LiveHub::new();
        let mut tap = hub.tap();
        let sink = hub.sink();
        let t = |id| MarketEvent::Trade(dataprovider::Trade { instrument_id: id, price: 1.0, size: 1.0, aggressor: None, ts: Utc::now(), source_code: "T" });
        sink.send(t(1));
        let _w = hub.watch(2);
        sink.send(t(1));
        sink.send(t(2));
        let mut q = quote("BINANCE");
        q.instrument_id = 2;
        q.last = Some(100.5);
        hub.tee_quote(&q);
        q.last = None;
        hub.tee_quote(&q);
        match tap.try_recv().unwrap() {
            Tapped::Event(MarketEvent::Trade(t)) => assert_eq!(t.instrument_id, 2),
            e => panic!("{e:?}"),
        }
        match tap.try_recv().unwrap() {
            Tapped::Last { instrument_id: 2, price, source_code: "BINANCE", .. } => assert_eq!(price, 100.5),
            e => panic!("{e:?}"),
        }
        assert!(tap.try_recv().is_err(), "nothing for unwatched listings or quotes without a last");
    }

    #[test]
    fn deeper_or_unknown_products_get_no_derived_book() {
        let hub = LiveHub::new();
        hub.tee_quote(&quote("BINANCE"));
        hub.tee_quote(&quote("NOPE"));
        assert!(hub.last_book(5).is_none());
    }
}
