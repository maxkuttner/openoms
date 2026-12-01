//! One feed's session, driven by what the core holds.
//!
//! Owns everything that is the same regardless of vendor: work out which held
//! instruments this feed covers and what it calls them, hand them to the feed,
//! and push newly held ones in mid-session. The feed itself only speaks its wire
//! protocol. Paired with [`crate::stream_supervisor`], a new vendor is one
//! `impl LiveQuoteFeed`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use dataprovider::{FeedSymbology, InstrumentRef, Quote, SymbolAdds};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::connectors::QuoteSource;
use crate::md::live::LiveHub;
use crate::stream_health::StreamHandle;
use crate::stream_supervisor::{Session, StreamResult};

/// The health reason of a feed with nothing held to price.
pub(crate) const IDLE: &str = "idle: nothing held to price";
/// Quotes buffered between a feed and the hub tee.
const QUOTE_TEE_CAPACITY: usize = 256;
/// How often an idle feed checks in (well under any feed's heartbeat).
const IDLE_CHECK: std::time::Duration = std::time::Duration::from_secs(10);

pub struct FeedSession {
    feed: Arc<dyn QuoteSource>,
    held: watch::Receiver<BTreeMap<i64, InstrumentRef>>,
    out: mpsc::Sender<Quote>,
    live: LiveHub,
    health: StreamHandle,
}

impl FeedSession {
    pub fn new(
        feed: Arc<dyn QuoteSource>,
        held: watch::Receiver<BTreeMap<i64, InstrumentRef>>,
        out: mpsc::Sender<Quote>,
        live: LiveHub,
        health: StreamHandle,
    ) -> Self {
        Self { feed, held, out, live, health }
    }
}

/// The held instruments `feed` prices, as `feed_symbol -> instrument_id`.
///
/// The mapping is 1:n (one feed symbol may price instruments on several venues),
/// so a `feed_symbol` collision keeps the last instrument id, in id order.
fn covered(feed: &dyn FeedSymbology, held: &BTreeMap<i64, InstrumentRef>) -> HashMap<String, i64> {
    held.values().filter_map(|i| feed.feed_symbol_of(i).map(|s| (s, i.id))).collect()
}

/// Wait for the held set to change. The sender lives as long as the gateway,
/// so a closed watch means shutdown: park rather than end the session.
async fn changed(held: &mut watch::Receiver<BTreeMap<i64, InstrumentRef>>) {
    if held.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[async_trait::async_trait]
impl Session for FeedSession {
    async fn run_once(&mut self) -> StreamResult {
        // Deliberately does not return to the supervisor while nothing is held:
        // an idle feed is not a closed stream, and reporting it as one would flap
        // the health badge and log a reconnect every time.
        // Idle is live with a reason, not "connecting": no attempt is running.
        // It re-checks in every IDLE_CHECK so it never reads stale.
        let mut idle = false;
        let known = loop {
            let known = covered(self.feed.as_ref(), &self.held.borrow_and_update());
            if !known.is_empty() {
                break known;
            }
            if !idle {
                self.health.set_idle(IDLE);
                idle = true;
            }
            tokio::select! {
                _ = changed(&mut self.held) => {}
                _ = tokio::time::sleep(IDLE_CHECK) => self.health.record_check(),
            }
        };
        if idle {
            self.health.set_connecting();
        }
        info!(source = self.feed.code(), count = known.len(), "quote feed: subscribing held set");

        let (add_tx, mut add_rx) = mpsc::channel::<SymbolAdds>(8);

        // The watcher never ends the session — only the feed decides that. Racing
        // them lets a new position be picked up without waiting for a reconnect.
        // Quotes pass through here on their way to the mark router so the hub
        // sees each one (one-level books for top-of-book products).
        let (quote_tx, mut quote_rx) = mpsc::channel::<Quote>(QUOTE_TEE_CAPACITY);
        let events = self.live.sink();
        let live = self.live.clone();
        let out = self.out.clone();
        let forward = async move {
            while let Some(q) = quote_rx.recv().await {
                live.tee_quote(&q);
                if out.send(q).await.is_err() {
                    warn!("quote feed: mark router gone, ending session");
                    break;
                }
            }
        };
        let session = async {
            let r = tokio::select! {
                r = self.feed.run_session(known.clone(), &quote_tx, &mut add_rx, &self.health, &events) => r.map_err(Into::into),
                r = watch_held(self.feed.as_ref(), &mut self.held, &add_tx, known) => r,
                // The forwarder stopped (mark router gone): end the session.
                _ = quote_tx.closed() => Ok(()),
            };
            // Close the tee so the forwarder drains what the feed already sent.
            drop(quote_tx);
            r
        };
        let (r, ()) = tokio::join!(session, forward);
        r
    }
}

/// On each change to the held set, push what this feed newly covers. Removals
/// are not sent: feeds cannot unsubscribe mid-session, and the next reconnect
/// builds from the current set.
async fn watch_held(
    feed: &dyn FeedSymbology,
    held: &mut watch::Receiver<BTreeMap<i64, InstrumentRef>>,
    add_tx: &mpsc::Sender<SymbolAdds>,
    mut known: HashMap<String, i64>,
) -> StreamResult {
    loop {
        changed(held).await;
        let latest = covered(feed, &held.borrow_and_update());
        let adds: SymbolAdds = latest.into_iter().filter(|(sym, _)| !known.contains_key(sym)).collect();
        if adds.is_empty() {
            continue;
        }
        info!(source = feed.code(), count = adds.len(), "quote feed: subscribing newly-held instruments");
        known.extend(adds.iter().map(|(s, i)| (s.clone(), *i)));
        if add_tx.send(adds).await.is_err() {
            // The feed dropped its receiver: the session is ending anyway. Park
            // rather than return, so the feed's own result is what the supervisor sees.
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use dataprovider::{
        DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, InstrumentRef, LiveQuoteFeed, LiveSink, ProviderError, Quote,
        SymbolAdds,
    };
    use tokio::sync::{mpsc, Notify};

    use crate::md::MarketDataGateway;
    use crate::stream_health::{StreamHealthRegistry, StreamKind};
    use crate::stream_supervisor::Session;

    #[derive(Debug, PartialEq)]
    enum Seen {
        Session(HashMap<String, i64>),
        Adds(SymbolAdds),
    }

    /// Covers venue "X" and calls a symbol by its lowercase; reports what it was
    /// asked to subscribe, and ends a session when `end` is notified.
    struct Fake {
        seen: mpsc::UnboundedSender<Seen>,
        end: Arc<Notify>,
    }

    impl DataProvider for Fake {
        fn code(&self) -> &'static str {
            "FAKE"
        }
    }

    impl FeedSymbology for Fake {
        fn candidates(&self) -> InstrumentFilter {
            InstrumentFilter { venue: Some("X"), ..Default::default() }
        }
        fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
            Some(symbol.to_lowercase())
        }
    }

    #[async_trait::async_trait]
    impl LiveQuoteFeed for Fake {
        async fn run_session(
            &self,
            symbols: HashMap<String, i64>,
            _out: &mpsc::Sender<Quote>,
            add_rx: &mut mpsc::Receiver<SymbolAdds>,
            _health: &dyn FeedHealth,
            _events: &LiveSink,
        ) -> Result<(), ProviderError> {
            let _ = self.seen.send(Seen::Session(symbols));
            loop {
                tokio::select! {
                    adds = add_rx.recv() => match adds {
                        Some(adds) => { let _ = self.seen.send(Seen::Adds(adds)); }
                        None => std::future::pending::<()>().await,
                    },
                    _ = self.end.notified() => return Ok(()),
                }
            }
        }
    }

    fn held(id: i64, symbol: &str, venue: &str) -> InstrumentRef {
        InstrumentRef { id, symbol: symbol.into(), instrument_class: None, asset_class: None, venue: Some(venue.into()) }
    }

    fn symbols(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
        pairs.iter().map(|(s, i)| (s.to_string(), *i)).collect()
    }

    /// A gateway, a session of the fake feed on it, and what the fake sees.
    fn setup() -> (MarketDataGateway, crate::md::session::FeedSession, mpsc::UnboundedReceiver<Seen>, Arc<Notify>) {
        let health = StreamHealthRegistry::new();
        let (md, _quotes) = MarketDataGateway::new(health.clone());
        let (seen, rx) = mpsc::unbounded_channel();
        let end = Arc::new(Notify::new());
        let session = md.session(Arc::new(Fake { seen, end: end.clone() }), health.handle("FAKE", "SPOT", StreamKind::Feed));
        (md, session, rx, end)
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
        tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.expect("the feed saw nothing").unwrap()
    }

    #[tokio::test]
    async fn a_feed_waits_until_something_it_covers_is_held() {
        let (md, mut session, mut rx, _end) = setup();
        md.handle().subscribe("held", vec![held(1, "AAA", "Y")]);
        tokio::spawn(async move { session.run_once().await });

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "no session while nothing it covers is held");

        md.handle().subscribe("held", vec![held(2, "ABC", "X")]);
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2)])));
    }

    /// Nothing to subscribe is idle, not an attempt in progress: live with a
    /// reason; once something is held the feed connects for real.
    #[tokio::test]
    async fn an_idle_feed_reads_live_idle_not_connecting() {
        use crate::stream_health::StreamState;
        let health = StreamHealthRegistry::new();
        let (md, _quotes) = MarketDataGateway::new(health.clone());
        let (seen, mut rx) = mpsc::unbounded_channel();
        let h = health.handle("FAKE", "SPOT", StreamKind::Feed);
        h.set_connecting();
        let mut session = md.session(Arc::new(Fake { seen, end: Arc::new(Notify::new()) }), h);
        tokio::spawn(async move { session.run_once().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let s = health.snapshot().remove(0);
        assert!(s.state == StreamState::Live, "idle is not connecting");
        assert_eq!(s.last_error.as_deref(), Some(super::IDLE));
        md.handle().subscribe("held", vec![held(2, "ABC", "X")]);
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2)])));
        assert!(health.snapshot()[0].state == StreamState::Connecting, "subscribing is an attempt");
    }

    #[tokio::test]
    async fn an_instrument_held_mid_session_is_added() {
        let (md, mut session, mut rx, _end) = setup();
        md.handle().subscribe("held", vec![held(2, "ABC", "X")]);
        tokio::spawn(async move { session.run_once().await });
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2)])));

        md.handle().subscribe("held", vec![held(3, "DEF", "X")]);
        assert_eq!(next(&mut rx).await, Seen::Adds(symbols(&[("def", 3)])));
    }

    /// Another owner's interest keeps an instrument subscribed when the held
    /// set drops it: a strategy trading a pair nobody holds keeps its prices.
    #[tokio::test]
    async fn a_strategy_interest_survives_the_held_set_dropping_it() {
        let (md, mut session, mut rx, end) = setup();
        md.handle().subscribe("held", vec![held(2, "ABC", "X")]);
        md.handle().subscribe("strategy:s", vec![held(2, "ABC", "X")]);
        tokio::spawn(async move {
            let _ = session.run_once().await;
            let _ = session.run_once().await;
        });
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2)])));

        md.handle().unsubscribe("held", &[2]);
        end.notify_one();
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2)])));
    }

    #[tokio::test]
    async fn an_unsubscribed_instrument_is_not_resubscribed_on_reconnect() {
        let (md, mut session, mut rx, end) = setup();
        md.handle().subscribe("held", vec![held(2, "ABC", "X"), held(3, "DEF", "X")]);
        tokio::spawn(async move {
            let _ = session.run_once().await;
            let _ = session.run_once().await;
        });
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2), ("def", 3)])));

        md.handle().unsubscribe("held", &[3]);
        end.notify_one();
        assert_eq!(next(&mut rx).await, Seen::Session(symbols(&[("abc", 2)])));
    }

    /// A feed that sends quotes and ends: every one still reaches the router, in order.
    #[tokio::test]
    async fn quotes_sent_before_session_end_all_reach_the_router() {
        struct Burst;
        impl DataProvider for Burst {
            fn code(&self) -> &'static str {
                "BURST"
            }
        }
        impl FeedSymbology for Burst {
            fn candidates(&self) -> InstrumentFilter {
                InstrumentFilter { venue: Some("X"), ..Default::default() }
            }
            fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
                Some(symbol.to_lowercase())
            }
        }
        #[async_trait::async_trait]
        impl LiveQuoteFeed for Burst {
            async fn run_session(
                &self,
                _symbols: HashMap<String, i64>,
                out: &mpsc::Sender<Quote>,
                _add_rx: &mut mpsc::Receiver<SymbolAdds>,
                _health: &dyn FeedHealth,
                _events: &LiveSink,
            ) -> Result<(), ProviderError> {
                for i in 0..200 {
                    let q = Quote {
                        instrument_id: i,
                        bid: 1.0,
                        ask: 2.0,
                        bid_size: 1,
                        ask_size: 1,
                        ts_recv: chrono::Utc::now(),
                        source_code: "BURST",
                        last: None,
                        delayed: false,
                    };
                    out.send(q).await.unwrap();
                }
                Ok(())
            }
        }
        let health = StreamHealthRegistry::new();
        let (md, mut quotes) = MarketDataGateway::new(health.clone());
        let mut session = md.session(Arc::new(Burst), health.handle("BURST", "SPOT", StreamKind::Feed));
        md.handle().subscribe("held", vec![held(2, "ABC", "X")]);
        let _ = session.run_once().await;
        for i in 0..200 {
            let q = tokio::time::timeout(Duration::from_secs(1), quotes.recv()).await.expect("quote lost").unwrap();
            assert_eq!(q.instrument_id, i);
        }
    }
}
