//! Live trades and order books per listing, fanned out to whoever watches.
//!
//! Feeds push [`MarketEvent`]s through a [`LiveSink`]; the hub keeps the latest
//! book per listing (so a new watcher starts with a picture, not a blank) and
//! broadcasts to watchers. Nothing here can block a feed: the sink takes a short
//! std lock and `broadcast::send` never waits, so a slow watcher lags and skips.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use dataprovider::{BookSnapshot, LiveSink, MarketEvent, Quote};
use tokio::sync::broadcast;

use crate::md::products::products;

const WATCH_CAPACITY: usize = 256;

#[derive(Default)]
struct Slot {
    tx: Option<broadcast::Sender<MarketEvent>>,
    book: Option<BookSnapshot>,
}

#[derive(Clone, Default)]
pub struct LiveHub(Arc<Mutex<HashMap<i64, Slot>>>);

impl LiveHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Events for one listing from now on; lagging receivers skip.
    pub fn watch(&self, instrument_id: i64) -> broadcast::Receiver<MarketEvent> {
        let mut slots = self.0.lock().unwrap();
        let slot = slots.entry(instrument_id).or_default();
        slot.tx.get_or_insert_with(|| broadcast::channel(WATCH_CAPACITY).0).subscribe()
    }

    /// The latest book seen for a listing, for a new watcher.
    pub fn last_book(&self, instrument_id: i64) -> Option<BookSnapshot> {
        self.0.lock().unwrap().get(&instrument_id).and_then(|s| s.book.clone())
    }

    /// What feeds emit into.
    pub fn sink(&self) -> LiveSink {
        let hub = self.clone();
        LiveSink::new(move |e| hub.publish(e))
    }

    fn publish(&self, event: MarketEvent) {
        let id = match &event {
            MarketEvent::Trade(t) => t.instrument_id,
            MarketEvent::Book(b) => b.instrument_id,
        };
        let mut slots = self.0.lock().unwrap();
        let slot = slots.entry(id).or_default();
        if let MarketEvent::Book(b) = &event {
            slot.book = Some(b.clone());
        }
        if let Some(tx) = &slot.tx {
            // No receivers is fine; a full channel overwrites its oldest.
            let _ = tx.send(event);
        }
    }

    /// Derive a one-level book from a quote, for products that only carry top of book.
    pub fn tee_quote(&self, q: &Quote) {
        static DEPTH: OnceLock<HashMap<&'static str, u8>> = OnceLock::new();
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

    #[test]
    fn deeper_or_unknown_products_get_no_derived_book() {
        let hub = LiveHub::new();
        hub.tee_quote(&quote("BINANCE"));
        hub.tee_quote(&quote("NOPE"));
        assert!(hub.last_book(5).is_none());
    }
}
