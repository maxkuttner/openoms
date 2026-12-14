//! Live quote capability — the "quote source" this crate's [`crate::DataProvider`]
//! docs have always named but never had.
//!
//! A feed's only job is to turn a vendor's wire format into [`Quote`]s and emit
//! them. It does not decide what to subscribe to (the caller passes a symbol set),
//! does not touch the database, and does not know who consumes the quotes — that
//! keeps vendor detail contained and lets a feed be tested with nothing but a
//! channel. Databento's session-scoped numeric ids, Binance's lowercase pair
//! strings: neither concept escapes into this interface, because neither means
//! anything to the other vendor.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use crate::error::ProviderError;
use crate::provider::DataProvider;

/// A normalized top-of-book quote, already resolved to our instrument id.
#[derive(Debug, Clone, Copy)]
pub struct Quote {
    pub instrument_id: i64,
    pub bid: f64,
    pub ask: f64,
    pub bid_size: u32,
    pub ask_size: u32,
    /// When we received it. This is the staleness clock — deliberately our clock,
    /// not the venue's, so a vendor with a skewed or absent timestamp cannot make
    /// a stale quote look fresh.
    pub ts_recv: DateTime<Utc>,
    /// Which feed produced this. A mark whose origin is unknown is not auditable,
    /// and failover cannot arbitrate between sources it cannot name.
    pub source_code: &'static str,
    /// Last trade price, when the feed carries one. A last-only quote has
    /// `bid == ask == 0.0` and `last: Some(..)`.
    pub last: Option<f64>,
    /// The feed knows this price is delayed (e.g. a 15-minute-delayed relay).
    pub delayed: bool,
}

impl Quote {
    pub fn mid(&self) -> f64 {
        (self.bid + self.ask) / 2.0
    }
}

/// Which side took liquidity: the aggressor of a trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

/// One print from a venue's trade stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Trade {
    pub instrument_id: i64,
    pub price: f64,
    pub size: f64,
    /// `None` when the venue does not say who aggressed.
    pub aggressor: Option<Side>,
    pub ts: DateTime<Utc>,
    pub source_code: &'static str,
}

/// An order-book snapshot: best level first on each side.
#[derive(Debug, Clone, PartialEq)]
pub struct BookSnapshot {
    pub instrument_id: i64,
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
    pub ts: DateTime<Utc>,
    pub source_code: &'static str,
    pub delayed: bool,
}

/// A feed whose trade stream for a listing starts and stops on its own
/// (e.g. IBKR tick-by-tick, a few at a time) says so: prints between `open`
/// and its close are the whole tape; outside, prints may be missing.
#[derive(Debug, Clone, PartialEq)]
pub struct TradeStream {
    pub instrument_id: i64,
    pub source_code: &'static str,
    pub open: bool,
    pub ts: DateTime<Utc>,
}

/// What a feed emits beyond quotes.
#[derive(Debug, Clone, PartialEq)]
pub enum MarketEvent {
    Trade(Trade),
    Book(BookSnapshot),
    TradeStream(TradeStream),
}

impl MarketEvent {
    pub fn instrument_id(&self) -> i64 {
        match self {
            MarketEvent::Trade(t) => t.instrument_id,
            MarketEvent::Book(b) => b.instrument_id,
            MarketEvent::TradeStream(s) => s.instrument_id,
        }
    }
}

/// A listing someone is watching live (a chart or book open on it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watching {
    /// When the current run of watchers began (the first of them opened).
    pub since: DateTime<Utc>,
    /// Orders listings by their newest watcher: higher = opened more recently.
    pub latest: u64,
}

/// Every listing watched live, by instrument id.
pub type Watched = std::collections::BTreeMap<i64, Watching>;

/// A cheap, clonable, never-blocking sender of [`MarketEvent`]s. Feeds that only
/// quote ignore it; the host decides where events go (a drop-on-full hub), so a
/// slow consumer can never stall a feed. The host may also say which listings
/// anyone watches ([`LiveSink::watched`]), for a feed whose costly streams
/// (e.g. IBKR tick-by-tick) should only run while someone looks.
#[derive(Clone)]
pub struct LiveSink {
    send: std::sync::Arc<dyn Fn(MarketEvent) + Send + Sync>,
    watched: Option<tokio::sync::watch::Receiver<Watched>>,
}

impl LiveSink {
    pub fn new(f: impl Fn(MarketEvent) + Send + Sync + 'static) -> Self {
        Self { send: std::sync::Arc::new(f), watched: None }
    }

    /// The same sink, telling feeds which listings are watched.
    pub fn with_watched(mut self, watched: tokio::sync::watch::Receiver<Watched>) -> Self {
        self.watched = Some(watched);
        self
    }

    /// A sink that discards everything.
    pub fn none() -> Self {
        Self::new(|_| {})
    }

    pub fn send(&self, event: MarketEvent) {
        (self.send)(event)
    }

    /// The watched listings, kept current by the host; `None` when the host
    /// does not say (nobody is taken to be watching).
    pub fn watched(&self) -> Option<tokio::sync::watch::Receiver<Watched>> {
        self.watched.clone()
    }
}

/// Why a listing is priced, most important first (lower = more important).
/// A feed with a cap on lines gives them out in this order: a held position
/// before an open order, before a listing someone is looking at, before a
/// watchlist row, before a background sweep (the option IV sweep), which so
/// only ever gets lines nobody else wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Held = 0,
    Orders = 1,
    Viewed = 2,
    Watchlist = 3,
    Sweep = 4,
}

/// What changed mid-session for one feed.
///
/// `added`: `external_symbol -> (instrument_id, priority)` for symbols newly
/// covered *or* whose id or priority changed (a feed already subscribed to
/// one just updates it). Carries the id because the feed must map its own
/// wire identity back to ours. `removed`: instrument ids nobody wants any
/// more; a feed drops them (and unsubscribes, if its protocol allows).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SymbolChanges {
    pub added: HashMap<String, (i64, Priority)>,
    pub removed: Vec<i64>,
}

impl SymbolChanges {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    /// Apply to a session's `symbol -> instrument_id` map: what to unsubscribe
    /// and what to subscribe on the wire, in that order. A symbol both removed
    /// and re-added (its id changed) stays subscribed; one already subscribed
    /// only has its id updated.
    pub fn apply(self, subscribed: &mut HashMap<String, i64>) -> (Vec<String>, Vec<String>) {
        let mut unsubscribe: Vec<String> =
            subscribed.iter().filter(|(_, id)| self.removed.contains(id)).map(|(s, _)| s.clone()).collect();
        for s in &unsubscribe {
            subscribed.remove(s);
        }
        let mut subscribe = Vec::new();
        for (s, (id, _)) in self.added {
            if subscribed.insert(s.clone(), id).is_none() {
                match unsubscribe.iter().position(|u| *u == s) {
                    Some(i) => {
                        unsubscribe.swap_remove(i);
                    }
                    None => subscribe.push(s),
                }
            }
        }
        unsubscribe.sort();
        subscribe.sort();
        (unsubscribe, subscribe)
    }
}

/// A session's starting symbols without their priorities, for feeds that
/// have no cap to give out.
pub fn symbol_ids(symbols: HashMap<String, (i64, Priority)>) -> HashMap<String, i64> {
    symbols.into_iter().map(|(s, (id, _))| (s, id)).collect()
}

/// Liveness reporting for a feed session.
///
/// A port, so this crate stays ignorant of how the host tracks health. Feeds must
/// report both: `on_connected` is the only thing that can distinguish "subscribed
/// and waiting on a quiet book" from "never got up", and `on_event` is the
/// freshness clock a failover policy reads to decide a source has gone stale.
pub trait FeedHealth: Send + Sync {
    /// Subscribed and the venue accepted the session.
    fn on_connected(&self);
    /// A quote arrived (the "last quote" clock; also proof of life).
    fn on_event(&self);
    /// Any other frame arrived (keepalive, ack, a record we discard): proof
    /// of life without a quote.
    fn on_check(&self) {}
    /// How often a live session hears from the venue at the least (its
    /// keepalive cadence); a session silent for twice this is stale.
    fn on_heartbeat_every(&self, _secs: u64) {}
    /// The session is up but its upstream is not (a broker's gateway lost its
    /// own connection): not live until `on_connected` again, with `reason` shown.
    fn on_reconnecting(&self, _reason: &str) {}
}

/// A [`FeedHealth`] that reports nowhere — for tests and for hosts that don't
/// track liveness.
pub struct NoFeedHealth;

impl FeedHealth for NoFeedHealth {
    fn on_connected(&self) {}
    fn on_event(&self) {}
}

/// Which instruments a feed is capable of pricing.
///
/// Declarative rather than a predicate so the seeding side can push it down into a
/// `WHERE` clause instead of scanning the whole catalog. Every `None` means "don't
/// constrain on this" — a feed that leaves `venue` open prices its symbol on every
/// venue that lists it, which is the 1:n case (one crypto pair, several exchanges).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstrumentFilter {
    pub instrument_class: Option<&'static str>,
    pub asset_class: Option<&'static str>,
    pub venue: Option<&'static str>,
}

impl InstrumentFilter {
    /// Whether `i` passes every `Some` field. A field the instrument has no
    /// value for does not match a constraint on it.
    pub fn matches(&self, i: &InstrumentRef) -> bool {
        let m = |want: Option<&str>, have: &Option<String>| match (want, have) {
            (None, _) => true,
            (Some(w), Some(h)) => w == h,
            (Some(_), None) => false,
        };
        m(self.instrument_class, &i.instrument_class) && m(self.asset_class, &i.asset_class) && m(self.venue, &i.venue)
    }

    /// Append this filter to a `WHERE` clause already in progress, returning the
    /// values to bind in the order they must be bound.
    ///
    /// Placeholders are numbered from `first_placeholder`, so a caller that already
    /// binds parameters can append after them. Values are bound, never interpolated
    /// — the column names are the only thing written into the SQL, and those are
    /// `&'static str` chosen here rather than anything caller-supplied.
    ///
    /// Every condition is `AND`-ed, so the caller must supply a leading predicate
    /// (`WHERE true`, or a real one) for the SQL to be well-formed.
    pub fn push_conditions(&self, sql: &mut String, first_placeholder: usize) -> Vec<&'static str> {
        use std::fmt::Write;

        let mut binds = Vec::new();
        for (column, value) in [
            ("instrument_class", self.instrument_class),
            ("asset_class", self.asset_class),
            ("venue", self.venue),
        ] {
            if let Some(v) = value {
                binds.push(v);
                let _ = write!(sql, " AND {column} = ${}", first_placeholder + binds.len() - 1);
            }
        }
        binds
    }
}

/// How a feed names the instruments it prices.
///
/// The counterpart to [`LiveQuoteFeed`]: that trait moves a vendor's *data*, this one
/// translates its *symbology*. Both live on the same struct so a vendor's naming rules
/// sit next to the code that speaks its protocol, rather than in a central table of
/// every feed's quirks.
///
/// [`to_feed_symbol`](FeedSymbology::to_feed_symbol) is deliberately pure — no I/O, no
/// database — so the fiddly cases (OSI padding, suffixes, case) are unit-testable.
pub trait FeedSymbology: DataProvider {
    /// The subset of the master catalog this feed can price.
    fn candidates(&self) -> InstrumentFilter;

    /// Translate a master `instrument.symbol` into what this feed calls it.
    ///
    /// `None` means the feed cannot express that instrument; the caller skips it.
    /// Returning `None` is not an error — it is how a feed declines a symbol that
    /// passed [`candidates`](FeedSymbology::candidates) but is malformed for its
    /// symbology.
    fn to_feed_symbol(&self, symbol: &str) -> Option<String>;

    /// What this feed calls `i`, when it prices it: `i` matches every `Some`
    /// field of [`candidates`](FeedSymbology::candidates) *and*
    /// [`to_feed_symbol`](FeedSymbology::to_feed_symbol) accepts its symbol.
    ///
    /// A feed whose wire identity is not a function of the symbol alone (a
    /// broker routing by its own contract id) overrides this.
    fn feed_symbol_of(&self, i: &InstrumentRef) -> Option<String> {
        if !self.candidates().matches(i) {
            return None;
        }
        self.to_feed_symbol(&i.symbol)
    }
}

/// What the core tells a market data gateway about one held instrument: enough
/// for a feed to decide whether it covers it and what to call it. Plain data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentRef {
    pub id: i64,
    pub symbol: String,
    pub instrument_class: Option<String>,
    pub asset_class: Option<String>,
    pub venue: Option<String>,
}

/// Whether `feed` subscribes this instrument: every `Some` field of
/// [`FeedSymbology::candidates`] must match, *and*
/// [`FeedSymbology::to_feed_symbol`] must accept the symbol. Checking only some
/// of the filter would over-report coverage.
pub fn covers(feed: &dyn FeedSymbology, i: &InstrumentRef) -> bool {
    feed.feed_symbol_of(i).is_some()
}

/// A source of live quotes.
#[async_trait::async_trait]
pub trait LiveQuoteFeed: DataProvider {
    /// Connect, subscribe `symbols`, and emit quotes until the session ends.
    ///
    /// `Ok(())` means the venue closed the stream cleanly; the supervisor
    /// reconnects either way. `symbols` is `external_symbol -> (instrument_id,
    /// priority)`. `add_rx` delivers what changed after the session started
    /// (a new position opened, a listing let go, a priority moved) — each feed
    /// subscribes and unsubscribes however its protocol allows.
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        events: &LiveSink,
    ) -> Result<(), ProviderError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SpotOnX;

    impl DataProvider for SpotOnX {
        fn code(&self) -> &'static str {
            "TEST"
        }
    }

    impl FeedSymbology for SpotOnX {
        fn candidates(&self) -> InstrumentFilter {
            InstrumentFilter { instrument_class: Some("SPOT"), asset_class: None, venue: Some("X") }
        }
        fn to_feed_symbol(&self, symbol: &str) -> Option<String> {
            (symbol != "BAD").then(|| symbol.to_lowercase())
        }
    }

    fn held(symbol: &str, class: Option<&str>, venue: Option<&str>) -> InstrumentRef {
        InstrumentRef {
            id: 1,
            symbol: symbol.into(),
            instrument_class: class.map(Into::into),
            asset_class: None,
            venue: venue.map(Into::into),
        }
    }

    /// Every `Some` field of the filter must match, a filter field against a
    /// missing column is no match, and a symbol the feed declines is not covered.
    #[test]
    fn covers_requires_every_filter_field_and_a_feed_symbol() {
        assert!(covers(&SpotOnX, &held("ABC", Some("SPOT"), Some("X"))));
        assert!(!covers(&SpotOnX, &held("ABC", Some("SPOT"), Some("Y"))));
        assert!(!covers(&SpotOnX, &held("ABC", Some("OPTION"), Some("X"))));
        assert!(!covers(&SpotOnX, &held("ABC", None, Some("X"))));
        assert!(!covers(&SpotOnX, &held("BAD", Some("SPOT"), Some("X"))));
    }

    #[test]
    fn changes_apply_to_a_session_map() {
        let mut subs: HashMap<String, i64> = [("A".to_string(), 1), ("B".to_string(), 2), ("C".to_string(), 3)].into_iter().collect();
        let changes = SymbolChanges {
            added: [("C".to_string(), (4, Priority::Held)), ("D".to_string(), (5, Priority::Viewed)), ("A".to_string(), (1, Priority::Held))]
                .into_iter()
                .collect(),
            removed: vec![2, 3],
        };
        let (unsub, sub) = changes.apply(&mut subs);
        assert_eq!(unsub, vec!["B".to_string()], "C re-added under another id stays subscribed");
        assert_eq!(sub, vec!["D".to_string()], "A already subscribed: only updated");
        let want: HashMap<String, i64> = [("A".to_string(), 1), ("C".to_string(), 4), ("D".to_string(), 5)].into_iter().collect();
        assert_eq!(subs, want);
    }

    #[test]
    fn empty_filter_adds_nothing() {
        let mut sql = String::from("WHERE true");
        let binds = InstrumentFilter::default().push_conditions(&mut sql, 1);
        assert_eq!(sql, "WHERE true");
        assert!(binds.is_empty());
    }

    /// Placeholders must count only the conditions actually emitted, so a filter
    /// that skips `asset_class` still numbers `venue` as `$2`, not `$3`.
    #[test]
    fn placeholders_are_contiguous_across_skipped_fields() {
        let f = InstrumentFilter {
            instrument_class: Some("OPTION"),
            asset_class: None,
            venue: Some("OPRA"),
        };
        let mut sql = String::from("WHERE true");
        let binds = f.push_conditions(&mut sql, 1);
        assert_eq!(sql, "WHERE true AND instrument_class = $1 AND venue = $2");
        assert_eq!(binds, vec!["OPTION", "OPRA"]);
    }

    /// A caller that already bound `$1` appends starting at `$2`; bind order must
    /// still match the returned vec.
    #[test]
    fn honours_a_placeholder_offset() {
        let f = InstrumentFilter { instrument_class: Some("SPOT"), asset_class: Some("CRYPTO"), venue: None };
        let mut sql = String::from("WHERE x = $1");
        let binds = f.push_conditions(&mut sql, 2);
        assert_eq!(sql, "WHERE x = $1 AND instrument_class = $2 AND asset_class = $3");
        assert_eq!(binds, vec!["SPOT", "CRYPTO"]);
    }
}
