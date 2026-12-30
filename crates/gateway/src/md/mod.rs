//! The market data gateway. It brings all prices in. The order side ([`crate::adapter`]) carries none.
//!
//! The core says what it wants priced and at what priority ([`MdHandle::subscribe`]).
//! The gateway picks the feed for each instrument and runs the sessions.
//! It sends every [`Quote`] on the one channel that [`MarketDataGateway::new`] returns.

pub mod bars;
pub mod closes;
pub mod contracts;
pub(crate) mod dbhist;
pub mod equs;
pub mod live;
pub mod occ;
pub mod opra;
pub mod plans;
pub mod products;
pub mod session;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub use dataprovider::Priority;
use dataprovider::{InstrumentRef, Quote};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::connectors::QuoteSource;
use crate::stream_health::{StreamHandle, StreamHealthRegistry, StreamKind};
use session::FeedSession;

/// The wanted instruments by id. Each has the best priority of any owner that wants it.
pub(crate) type Wanted = BTreeMap<i64, (InstrumentRef, Priority)>;

/// Quotes that can wait for the mark router. When the queue is full, feeds block.
const QUOTE_CHANNEL_CAPACITY: usize = 1024;

/// The core's handle on the market data gateway. It says what the core wants priced.
///
/// Each subscription has an owner (the held set, a strategy, open orders) and a [`Priority`].
/// An instrument stays subscribed while any owner wants it, at the best priority of those owners.
/// So when one owner lets go, it never drops another owner's subscription.
#[derive(Clone)]
pub struct MdHandle(Arc<Interests>);

/// Instrument id to (what to subscribe, each owner's priority).
type Owners = BTreeMap<i64, (InstrumentRef, BTreeMap<String, Priority>)>;

struct Interests {
    /// The union of all owners' wants. Feed sessions watch it.
    wanted: watch::Sender<Wanted>,
    owners: Mutex<Owners>,
}

impl MdHandle {
    fn new() -> Self {
        let (wanted, _) = watch::channel(Wanted::new());
        Self(Arc::new(Interests { wanted, owners: Mutex::new(BTreeMap::new()) }))
    }

    /// Says that `owner` wants these instruments priced at `priority`.
    /// It inserts new instruments and replaces existing ones by id.
    pub fn subscribe(&self, owner: &str, priority: Priority, instruments: Vec<InstrumentRef>) {
        self.update(|owners| {
            for i in instruments {
                let entry = owners.entry(i.id).or_insert_with(|| (i.clone(), BTreeMap::new()));
                entry.0 = i;
                entry.1.insert(owner.to_string(), priority);
            }
        });
    }

    /// Says that `owner` no longer wants these instruments.
    /// Running sessions drop an instrument that no owner wants: the feed cancels its line or unsubscribes.
    pub fn unsubscribe(&self, owner: &str, instrument_ids: &[i64]) {
        self.update(|owners| {
            for id in instrument_ids {
                if let Some((_, who)) = owners.get_mut(id) {
                    who.remove(owner);
                }
            }
        });
    }

    /// Drops everything that `owner` wanted.
    pub fn unsubscribe_owner(&self, owner: &str) {
        self.update(|owners| {
            for (_, who) in owners.values_mut() {
                who.remove(owner);
            }
        });
    }

    /// The best priority for `instrument_id`, or `None` if no owner wants it.
    pub fn priority(&self, instrument_id: i64) -> Option<Priority> {
        self.0.wanted.borrow().get(&instrument_id).map(|(_, p)| *p)
    }

    fn update(&self, change: impl FnOnce(&mut Owners)) {
        let mut owners = self.0.owners.lock().unwrap();
        change(&mut owners);
        owners.retain(|_, (_, who)| !who.is_empty());
        let union: Wanted = owners
            .iter()
            .filter_map(|(id, (i, who))| Some((*id, (i.clone(), who.values().min().copied()?))))
            .collect();
        self.0.wanted.send_if_modified(|wanted| {
            if *wanted == union {
                return false;
            }
            *wanted = union;
            true
        });
    }

    /// Every instrument that any owner wants priced.
    pub fn wanted_ids(&self) -> Vec<i64> {
        self.0.wanted.borrow().keys().copied().collect()
    }

    /// Makes every feed session re-check what it covers, though the wanted set is unchanged.
    /// Use it when a feed learns something new about a listing, such as its IBKR conId.
    pub(crate) fn recheck_coverage(&self) {
        self.0.wanted.send_modify(|_| {});
    }

    pub(crate) fn watch(&self) -> watch::Receiver<Wanted> {
        self.0.wanted.subscribe()
    }
}

pub struct MarketDataGateway {
    quote_tx: mpsc::Sender<Quote>,
    held: MdHandle,
    live: live::LiveHub,
    health: StreamHealthRegistry,
}

impl MarketDataGateway {
    /// Creates the gateway and the one receiver of every quote. The mark router reads it.
    pub fn new(health: StreamHealthRegistry) -> (Self, mpsc::Receiver<Quote>) {
        let (quote_tx, quote_rx) = mpsc::channel(QUOTE_CHANNEL_CAPACITY);
        (Self { quote_tx, held: MdHandle::new(), live: live::LiveHub::new(), health }, quote_rx)
    }

    /// Live trades and books, sent to subscribers per listing.
    pub fn live(&self) -> live::LiveHub {
        self.live.clone()
    }

    pub fn handle(&self) -> MdHandle {
        self.held.clone()
    }

    /// Starts every connector's public feed, supervised under its label, for the life of the process.
    /// Nothing registers or restarts these feeds, because a public feed has no credential that can change.
    pub fn start_public_feeds(&self) {
        for connector in crate::connectors::all() {
            if let Some(feed) = connector.public_feed() {
                let health = self.health.handle(connector.manifest().code, "SPOT", StreamKind::Feed);
                self.start_vendor_feed((feed.source)(), feed.label, health);
            }
        }
    }

    /// Runs one feed under `supervise(label, …)`.
    /// The caller keeps the handle to stop it. A feed with a credential needs this, because the key can change.
    pub fn start_vendor_feed(&self, source: Arc<dyn QuoteSource>, label: &'static str, health: StreamHandle) -> JoinHandle<()> {
        let session = self.session(source, health.clone());
        // `supervise` never returns. The block gives the task a `()` output.
        tokio::spawn(async move {
            crate::stream_supervisor::supervise(label, health, session).await;
        })
    }

    pub(crate) fn session(&self, source: Arc<dyn QuoteSource>, health: StreamHandle) -> FeedSession {
        FeedSession::new(source, self.held.watch(), self.quote_tx.clone(), self.live.clone(), health)
    }
}
