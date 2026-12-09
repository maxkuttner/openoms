//! IBKR TWS as a market-data product: live quotes for the held IBKR listings
//! (`reqMktData` on the connection's IB Gateway session) and official closes
//! from IBKR's daily bars.
//!
//! Both use whichever IBKR connection's client is up (LIVE first, then PAPER):
//! market data belongs to the IBKR login, not to one trading environment, and
//! the session supervisor owns connecting (see [`super::stream`]). Neither
//! sends anything on its own heartbeat: the session's `server_time` ping is
//! untouched.
//!
//! What an instrument's IBKR contract is comes from the core
//! ([`Listings`], filled from `broker_instrument` rows with a conId): the
//! symbol alone cannot name an IBKR contract.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use dataprovider::{
    DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, InstrumentRef, LiveQuoteFeed, LiveSink, MarketEvent, Priority, ProviderError, Quote,
    SymbolChanges, Trade, TradeStream, Watched,
};
use futures_util::stream::{AbortHandle, Abortable, BoxStream, SelectAll};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::client::{LineCancel, SecType, TickField, TickStream, TwsClient, TwsError, TwsEvent, TwsTick, TwsTrade};
use super::exchanges;
use crate::md::bars::{aggregate, request_chunks, Bar, BarOrigin, BarSize, BarSource, BarTier, FetchError};
use crate::md::closes::{CloseKind, CloseSource};
use crate::md::plans::{observations, Level, Observation};
use crate::md::MdHandle;

/// The product code (and `Quote.source_code`) of IBKR market data.
pub const SOURCE_CODE: &str = "IBKR_TWS";
/// Its supervisor's name in the stream registry and logs.
pub const LABEL: &str = "IBKR_TWS/QUOTES";
/// The `StreamRegistry` key of the running quote session.
pub const STREAM_CODE: &str = "ibkr-tws-quotes";
/// Simultaneous market-data lines the OMS takes. IBKR grants 100 by default
/// (more with commissions or booster packs); the rest stay free for TWS itself.
/// At the cap, lines go by [`Priority`]: a better one takes the line of the
/// worst open one, never the reverse.
pub const IBKR_MAX_LINES: usize = 90;
/// Simultaneous tick-by-tick trade streams the OMS takes (IBKR allows few:
/// 3 at the base allowance). They go to listings someone watches live and
/// wants at [`Priority::Viewed`] or better, by priority, then the most
/// recently watched; the rest get no trades.
pub const IBKR_MAX_TICK_BY_TICK: usize = 3;
/// The stream-health reason while IB Gateway has lost IBKR (1100).
pub const GATEWAY_LOST: &str = "IB Gateway lost its connection to IBKR";
/// The stream-health reason while an IBKR market data farm is broken (2103).
pub const FARM_BROKEN: &str = "IBKR market data farm disconnected";
/// Why a wanted listing has no IBKR line (the cap is full of lines at its
/// priority or better, or a better one took its line).
pub const LINE_LIMIT_REASON: &str = "IBKR line limit";
/// IBKR's historical-data pacing: at most this many requests per window …
pub const HISTORY_MAX_REQUESTS: usize = 60;
/// Of those, bar history may take this many; closes keep the rest, so a long
/// backfill cannot starve them.
pub(crate) const HISTORY_BAR_REQUESTS: usize = 50;
const HISTORY_WINDOW: Duration = Duration::from_secs(600);
/// … and no identical request within this gap.
const HISTORY_IDENTICAL_GAP: Duration = Duration::from_secs(15);
/// How often a quote session checks that its client is still connected.
const CONNECTED_CHECK: Duration = Duration::from_secs(15);
/// How often the listings are re-read with no change to what is wanted (a
/// conId learned since, a failed read).
const LISTINGS_RECHECK: Duration = Duration::from_secs(60);
/// IBKR's "max number of tickers has been reached": its own line limit,
/// retried like ours when a line frees up.
const TICKER_LIMIT: i32 = 101;

/// One instrument's IBKR contract: what `reqMktData` and history need.
#[derive(Debug, Clone, PartialEq)]
pub struct IbkrListing {
    pub con_id: i64,
    pub sec_type: SecType,
    /// Where IBKR routes it: SMART for stocks, the exchange for a future.
    pub exchange: String,
}

impl IbkrListing {
    /// From a `broker_instrument` row (`broker_code = 'IBKR_TWS'`): its
    /// `native_id` (the conId), the instrument's class and `broker_exchange`.
    pub fn from_row(native_id: &str, instrument_class: Option<&str>, broker_exchange: Option<&str>) -> Option<Self> {
        let con_id = native_id.trim().parse::<i64>().ok().filter(|c| *c > 0)?;
        let exchange = broker_exchange.map(str::trim).filter(|e| !e.is_empty());
        let (sec_type, exchange) = match instrument_class {
            Some("FUTURE") => (SecType::Fut, exchange?.to_string()),
            Some("OPTION") => (SecType::Opt, exchange.unwrap_or("SMART").to_string()),
            _ => (SecType::Stk, "SMART".to_string()),
        };
        Some(Self { con_id, sec_type, exchange })
    }
}

/// What the core knows of the wanted instruments' IBKR contracts, by
/// instrument id. Unloaded until first filled (see [`follow_listings`]).
#[derive(Default)]
pub struct Listings {
    known: RwLock<Option<HashMap<i64, IbkrListing>>>,
    /// One refresh at a time, so the last one written is of the latest wanted set.
    refreshing: tokio::sync::Mutex<()>,
    /// The core's read, for looking up one listing on demand (see [`Listings::resolve`]).
    reader: RwLock<Option<ListingsRead>>,
}

/// The core's read of the IBKR contracts of some instrument ids.
pub type ListingsRead = Arc<dyn Fn(Vec<i64>) -> futures_util::future::BoxFuture<'static, Result<HashMap<i64, IbkrListing>, String>> + Send + Sync>;

/// A [`Listings`] lookup.
#[derive(Debug, PartialEq)]
pub enum Lookup {
    /// The core has not told yet.
    NotLoaded,
    /// No IBKR contract for this instrument.
    Unknown,
    Known(IbkrListing),
}

impl Listings {
    /// Replace everything known (the core's latest read). Whether it changed.
    pub fn replace(&self, listings: HashMap<i64, IbkrListing>) -> bool {
        let mut known = self.known.write().unwrap();
        let changed = known.as_ref() != Some(&listings);
        *known = Some(listings);
        changed
    }

    pub fn get(&self, instrument_id: i64) -> Lookup {
        match self.known.read().unwrap().as_ref() {
            None => Lookup::NotLoaded,
            Some(m) => m.get(&instrument_id).cloned().map_or(Lookup::Unknown, Lookup::Known),
        }
    }

    /// Let [`Listings::resolve`] read a listing the last refresh did not have.
    pub fn set_reader(&self, read: ListingsRead) {
        *self.reader.write().unwrap() = Some(read);
    }

    /// `instrument_id`'s contract: from the last refresh, else read now for
    /// this one id (a listing just opened in Trade, or just held, is wanted
    /// before the next refresh has run). Without a reader, as [`Listings::get`].
    pub async fn resolve(&self, instrument_id: i64) -> Result<Lookup, String> {
        let had = self.get(instrument_id);
        if matches!(had, Lookup::Known(_)) {
            return Ok(had);
        }
        let read = self.reader.read().unwrap().clone();
        let Some(read) = read else { return Ok(had) };
        let found = read(vec![instrument_id]).await?;
        Ok(found.get(&instrument_id).cloned().map_or(Lookup::Unknown, Lookup::Known))
    }
}

impl Listings {
    /// Re-read the contracts of everything `md` wants with `read` (the core's
    /// database read) and, when they changed, have the feeds re-judge what
    /// they cover: a listing wanted before its conId was known gets its line.
    pub async fn refresh<F, Fut>(&self, md: &MdHandle, read: &F)
    where
        F: Fn(Vec<i64>) -> Fut,
        Fut: std::future::Future<Output = Result<HashMap<i64, IbkrListing>, String>>,
    {
        let _one = self.refreshing.lock().await;
        match read(md.wanted_ids()).await {
            Ok(l) => {
                if self.replace(l) {
                    md.recheck_coverage();
                }
            }
            Err(e) => warn!(error = %e, "IBKR listings: could not read, keeping the last"),
        }
    }
}

/// Keep `listings` to the IBKR contracts of everything wanted, whoever wants
/// it (held, orders, strategies, viewers, watchlists): on every change to the
/// wanted set, and every [`LISTINGS_RECHECK`]. Runs for the life of the process.
pub async fn follow_listings<F, Fut>(md: MdHandle, listings: Arc<Listings>, read: F)
where
    F: Fn(Vec<i64>) -> Fut,
    Fut: std::future::Future<Output = Result<HashMap<i64, IbkrListing>, String>>,
{
    let mut wanted = md.watch();
    loop {
        wanted.borrow_and_update();
        listings.refresh(&md, &read).await;
        tokio::select! {
            r = wanted.changed() => {
                if r.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            _ = tokio::time::sleep(LISTINGS_RECHECK) => {}
        }
    }
}

/// The process-wide listings the core fills (see the binary's `market_data`).
pub fn listings() -> Arc<Listings> {
    static LISTINGS: OnceLock<Arc<Listings>> = OnceLock::new();
    LISTINGS.get_or_init(Default::default).clone()
}

/// Held listings left without a line, by instrument id, with why.
#[derive(Default)]
pub struct LineBook(Mutex<HashMap<i64, (Option<i32>, String)>>);

/// Why a line was refused: IBKR's error code (none for our own line limit)
/// and the message to show.
#[derive(Debug, Clone, PartialEq)]
pub struct LineRefusal {
    pub code: Option<i32>,
    pub message: String,
}

impl LineBook {
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn refuse(&self, instrument_id: i64, code: Option<i32>, why: impl Into<String>) {
        self.0.lock().unwrap().insert(instrument_id, (code, why.into()));
    }

    fn refusal(&self, instrument_id: i64) -> Option<LineRefusal> {
        self.0.lock().unwrap().get(&instrument_id).map(|(code, message)| LineRefusal { code: *code, message: message.clone() })
    }

    fn reason(&self, instrument_id: i64) -> Option<String> {
        self.refusal(instrument_id).map(|r| r.message)
    }

    /// `instrument_id` has a line again, or nobody wants it: no reason.
    fn forget(&self, instrument_id: i64) {
        self.0.lock().unwrap().remove(&instrument_id);
    }
}

/// What a held listing's NoPrice says when IBKR refused its line with `code`.
pub fn refusal_reason(code: i32, message: &str) -> String {
    match code {
        354 => "IBKR: no market data subscription".into(),
        10168 => "IBKR: no market data subscription and delayed data not enabled".into(),
        10197 => "IBKR: market data taken by a competing live session".into(),
        200 => "IBKR: no such contract".into(),
        _ => {
            // IBKR's text goes to browsers: keep it short.
            let message: String = message.chars().take(MAX_REFUSAL_TEXT).collect();
            format!("IBKR refused the line ({code}): {message}")
        }
    }
}

/// Most characters of IBKR's own error text kept in a refusal.
const MAX_REFUSAL_TEXT: usize = 160;

fn lines() -> Arc<LineBook> {
    static LINES: OnceLock<Arc<LineBook>> = OnceLock::new();
    LINES.get_or_init(Default::default).clone()
}

/// Why the running IBKR quote session has no line for `instrument_id`:
/// `Some("IBKR line limit")`, or IBKR's refusal of the line (see
/// [`refusal_reason`]); `None` when it has one or never tried.
pub fn unsubscribed_reason(instrument_id: i64) -> Option<String> {
    lines().reason(instrument_id)
}

/// Like [`unsubscribed_reason`], with IBKR's error code (none for the line limit).
pub fn line_refusal(instrument_id: i64) -> Option<LineRefusal> {
    lines().refusal(instrument_id)
}

/// Forget every line refusal of the process-wide book: the quote feed was
/// stopped, so "IBKR line limit" or a refusal no longer says anything.
pub fn clear_refusals() {
    lines().clear();
}

/// The farm a 2103/2104/2106/2108 notice is about ("…:usfarm" or, for
/// 2108, "…on demand.usfarm" → "usfarm").
fn farm_of(message: &str) -> String {
    // Farm names can carry dots ("usfarm.nj"), so split on the separator
    // IBKR puts before the name, not on every dot.
    let name = match message.rsplit_once(':') {
        Some((_, farm)) => farm,
        None => message.rsplit_once("demand.").map_or(message, |(_, farm)| farm),
    };
    name.trim().to_string()
}

/// How a source finds a connected IBKR client.
pub type ClientFn = Arc<dyn Fn() -> Option<Arc<dyn TwsClient>> + Send + Sync>;

/// Any connected IBKR session, LIVE's else PAPER's, with its connection code.
fn any_live() -> Option<(String, Arc<dyn TwsClient>)> {
    ["LIVE", "PAPER"].into_iter().find_map(|env| {
        let code = super::connection_code(env);
        super::live_client(&code).map(|c| (code, c))
    })
}

/// Any connected IBKR session: LIVE's, else PAPER's.
pub fn any_live_client() -> Option<Arc<dyn TwsClient>> {
    any_live().map(|(_, c)| c)
}

/// The connection code of [`any_live_client`]'s session.
pub fn any_live_connection() -> Option<String> {
    any_live().map(|(code, _)| code)
}

fn process_client() -> ClientFn {
    Arc::new(any_live_client)
}

/// How a source finds which IBKR connection (its `broker_connection` code)
/// it is on.
pub type ConnectionFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// What one line says of its venue's entitlement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineState {
    Live { delayed: bool },
    Refused { code: i32 },
}

/// Per venue, what its lines say the connection may see: any realtime line
/// → `Realtime`; else any delayed line → `Delayed`; else every line refused
/// for want of a subscription (354, 10168) → `None`. Other refusals (a
/// competing session, the line limit, …) say nothing of the entitlement: no
/// entry for that venue. Each with why, in venue order.
pub(crate) fn venue_levels(lines: &[(String, LineState)]) -> Vec<(String, Level, String)> {
    let mut by_venue: BTreeMap<&str, Vec<LineState>> = BTreeMap::new();
    for (venue, state) in lines {
        by_venue.entry(venue.as_str()).or_default().push(*state);
    }
    by_venue
        .into_iter()
        .filter_map(|(venue, states)| {
            let (level, reason) = if states.contains(&LineState::Live { delayed: false }) {
                (Level::Realtime, "IBKR: realtime quotes".to_string())
            } else if states.contains(&LineState::Live { delayed: true }) {
                (Level::Delayed, "IBKR: delayed quotes only".to_string())
            } else {
                let code = states.iter().find_map(|s| match s {
                    LineState::Refused { code } => Some(*code),
                    LineState::Live { .. } => None,
                })?;
                if !states.iter().all(|s| matches!(s, LineState::Refused { code: 354 | 10168 })) {
                    return None;
                }
                (Level::None, refusal_reason(code, ""))
            };
            Some((venue.to_string(), level, reason))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Quotes
// ---------------------------------------------------------------------------

/// One line's latest state, from ticks that arrive one field at a time.
#[derive(Debug, Default)]
struct Line {
    bid: Option<f64>,
    ask: Option<f64>,
    bid_size: u32,
    ask_size: u32,
    last: Option<f64>,
    delayed: bool,
}

impl Line {
    /// Apply one tick; whether anything changed.
    fn apply(&mut self, tick: TwsTick) -> bool {
        let size = |v: f64| v.clamp(0.0, u32::MAX as f64) as u32;
        let before = (self.bid, self.ask, self.bid_size, self.ask_size, self.last, self.delayed);
        match tick {
            TwsTick::DataType { delayed } => self.delayed = delayed,
            TwsTick::Cleared { field: TickField::Bid } => self.bid = None,
            TwsTick::Cleared { field: TickField::Ask } => self.ask = None,
            TwsTick::Cleared { .. } | TwsTick::Ended { .. } => {}
            TwsTick::Value { field, value, delayed } => {
                self.delayed = delayed || (self.delayed && !matches!(field, TickField::Bid | TickField::Ask | TickField::Last));
                match field {
                    TickField::Bid => self.bid = Some(value),
                    TickField::Ask => self.ask = Some(value),
                    TickField::Last => self.last = Some(value),
                    TickField::BidSize => self.bid_size = size(value),
                    TickField::AskSize => self.ask_size = size(value),
                }
            }
        }
        before != (self.bid, self.ask, self.bid_size, self.ask_size, self.last, self.delayed)
    }

    /// The complete quote: the book with the last trade, or last-only
    /// (`bid == ask == 0`) while there is no two-sided book. A crossed book
    /// (bid above ask, e.g. one side stale across a delayed feed) is not a
    /// two-sided book: its mid would be no price.
    fn quote(&self, instrument_id: i64) -> Option<Quote> {
        let (bid, ask, bid_size, ask_size) = match (self.bid, self.ask) {
            (Some(b), Some(a)) if b <= a => (b, a, self.bid_size, self.ask_size),
            _ if self.last.is_some() => (0.0, 0.0, 0, 0),
            _ => return None,
        };
        Some(Quote {
            instrument_id,
            bid,
            ask,
            bid_size,
            ask_size,
            ts_recv: chrono::Utc::now(),
            source_code: SOURCE_CODE,
            last: self.last,
            delayed: self.delayed,
        })
    }
}

/// Every open line's ticks, tagged by instrument id; `None` = the line ended.
type Lines = SelectAll<Abortable<BoxStream<'static, (i64, Option<TwsTick>)>>>;

/// Where a line's ticks live while it is open; emptied to drop them at once.
type Slot = Arc<Mutex<Option<TickStream>>>;

/// `id`'s items out of `slot`, then `(id, None)` when IBKR ends the line. An
/// emptied slot ends the stream without the marker.
fn line_stream<T: Send + 'static>(id: i64, slot: Arc<Mutex<Option<BoxStream<'static, T>>>>) -> BoxStream<'static, (i64, Option<T>)> {
    futures_util::stream::poll_fn(move |cx| {
        let mut ticks = slot.lock().unwrap();
        let Some(stream) = ticks.as_mut() else { return std::task::Poll::Ready(None) };
        match stream.poll_next_unpin(cx) {
            std::task::Poll::Ready(Some(t)) => std::task::Poll::Ready(Some((id, Some(t)))),
            std::task::Poll::Ready(None) => {
                *ticks = None;
                std::task::Poll::Ready(Some((id, None)))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .boxed()
}

/// One open line.
struct OpenLine {
    priority: Priority,
    slot: Slot,
    /// Wakes the session to drop the emptied stream from [`Lines`].
    abort: AbortHandle,
    cancel: LineCancel,
}

impl OpenLine {
    /// Drop its ticks now (and with them ibapi's subscription) and its stream.
    fn close(&self) {
        self.slot.lock().unwrap().take();
        self.abort.abort();
    }
}

/// One quote session's lines.
///
/// A line is cancelled with its awaited `cancelMktData` ([`LineCancel`]) and
/// its ticks are dropped at once, so a swap at the cap sends every cancel
/// before any new request. A closed line's stream ends without its
/// `(id, None)` marker, so it is not taken for a line IBKR ended.
#[derive(Default)]
struct LineSet {
    /// Open lines, by instrument id.
    open: BTreeMap<i64, OpenLine>,
    /// Wanted listings refused for the cap, retried when a line frees up.
    capped: BTreeMap<i64, Priority>,
    /// Lines IBKR refused (other than for its ticker limit): reported, not
    /// counted against the cap, retried by the next session.
    refused: BTreeSet<i64>,
    /// Each line's latest state.
    ticks: HashMap<i64, Line>,
    streams: Lines,
}

impl LineSet {
    /// Cancel `id`'s line at IBKR, if open, and drop it.
    async fn cancel(&mut self, id: i64) {
        self.ticks.remove(&id);
        if let Some(OpenLine { slot, abort, cancel, .. }) = self.open.remove(&id) {
            cancel().await;
            slot.lock().unwrap().take();
            abort.abort();
        }
    }

    /// Drop `id`'s line IBKR already ended; its priority, if it was open.
    fn ended(&mut self, id: i64) -> Option<Priority> {
        self.ticks.remove(&id);
        let line = self.open.remove(&id)?;
        line.close();
        Some(line.priority)
    }

    /// The open line a listing at `priority` may take at the cap: the worst
    /// one (highest id among equals), when strictly worse than `priority`.
    fn victim(&self, priority: Priority) -> Option<(i64, Priority)> {
        let (worst, id) = self.open.iter().map(|(id, l)| (l.priority, *id)).max()?;
        (worst > priority).then_some((id, worst))
    }

    /// Each open line's listing and priority.
    fn priorities(&self) -> Vec<(i64, Priority)> {
        self.open.iter().map(|(id, l)| (*id, l.priority)).collect()
    }

    fn known(&self, id: i64) -> bool {
        self.open.contains_key(&id) || self.refused.contains(&id)
    }
}

/// Where a trade stream's prints live while it is open.
type TradeSlot = Arc<Mutex<Option<BoxStream<'static, TwsTrade>>>>;

/// IBKR's "max number of tick-by-tick requests has been reached": its own
/// cap, retried like an end without a code.
const TICK_BY_TICK_LIMIT: i32 = 10190;
/// How long a session's exit waits for its trade-stream cancels.
const EXIT_CANCELS: Duration = Duration::from_secs(5);

/// One quote session's tick-by-tick trade streams, at most
/// [`IBKR_MAX_TICK_BY_TICK`]. Cancelled like quote lines: the awaited cancel
/// goes out before any replacement is asked for. Each open and close is
/// signalled to the hub ([`MarketEvent::TradeStream`]), so the bar builder
/// knows which minutes it saw whole.
struct TradeSet {
    open: BTreeMap<i64, (TradeSlot, AbortHandle, LineCancel)>,
    /// Streams IBKR refused this session: not asked for again.
    refused: BTreeSet<i64>,
    /// Streams IBKR ended without a refusal (its tick-by-tick cap, no code):
    /// asked for again on the next change to who watches, or once one of
    /// ours frees up.
    deferred: BTreeSet<i64>,
    streams: SelectAll<Abortable<BoxStream<'static, (i64, Option<TwsTrade>)>>>,
    live: LiveSink,
}

impl TradeSet {
    fn new(live: LiveSink) -> Self {
        Self { open: BTreeMap::new(), refused: BTreeSet::new(), deferred: BTreeSet::new(), streams: SelectAll::new(), live }
    }

    fn signal(&self, id: i64, open: bool) {
        self.live.send(MarketEvent::TradeStream(TradeStream { instrument_id: id, source_code: SOURCE_CODE, open, ts: chrono::Utc::now() }));
    }

    async fn cancel(&mut self, id: i64) {
        if let Some((slot, abort, cancel)) = self.open.remove(&id) {
            cancel().await;
            slot.lock().unwrap().take();
            abort.abort();
            self.signal(id, false);
        }
    }

    /// IBKR ended `id`'s stream with `code`: drop it; a refusal is not asked
    /// for again this session, IBKR's cap or an uncoded end only later.
    fn ended(&mut self, id: i64, code: Option<i32>) {
        if let Some((slot, abort, _)) = self.open.remove(&id) {
            slot.lock().unwrap().take();
            abort.abort();
            self.signal(id, false);
        }
        match code {
            None | Some(TICK_BY_TICK_LIMIT) => self.deferred.insert(id),
            Some(_) => self.refused.insert(id),
        };
    }

    /// The session is ending: cancel every stream (awaited, bounded), so
    /// the next session's requests are not refused for streams still open.
    async fn close_all(&mut self) {
        let ids: Vec<i64> = self.open.keys().copied().collect();
        let all = async {
            for id in ids {
                self.cancel(id).await;
            }
        };
        if tokio::time::timeout(EXIT_CANCELS, all).await.is_err() {
            warn!("IBKR quotes: trade stream cancels timed out at session end");
            for id in std::mem::take(&mut self.open).into_keys() {
                self.signal(id, false);
            }
        }
    }
}

/// Which listings get a trade stream: of those with an open line at
/// [`Priority::Viewed`] or better that someone watches (and IBKR has not
/// refused), the best priorities, then the most recently watched, up to
/// [`IBKR_MAX_TICK_BY_TICK`].
fn trade_picks(lines: impl Iterator<Item = (i64, Priority)>, watched: &Watched, refused: &BTreeSet<i64>) -> BTreeSet<i64> {
    let mut candidates: Vec<(Priority, std::cmp::Reverse<u64>, i64)> = lines
        .filter(|(id, p)| *p <= Priority::Viewed && !refused.contains(id))
        .filter_map(|(id, p)| watched.get(&id).map(|w| (p, std::cmp::Reverse(w.latest), id)))
        .collect();
    candidates.sort_unstable();
    candidates.into_iter().take(IBKR_MAX_TICK_BY_TICK).map(|(_, _, id)| id).collect()
}

/// IBKR live quotes for the held listings it has a contract for, on the
/// venues IBKR relays. One line per listing, at most [`IBKR_MAX_LINES`].
pub struct IbkrQuotes {
    client: ClientFn,
    /// Which connection the observed entitlements are of, asked with the
    /// client at session start.
    connection: ConnectionFn,
    listings: Arc<Listings>,
    lines: Arc<LineBook>,
    /// Market data farms reported broken on the current connection. Kept
    /// across quote sessions (a line ended, 1101, a rebuild): IBKR does not
    /// re-announce a broken farm to a new subscription, only on a new
    /// connection, which clears it.
    farms: Mutex<Farms>,
    /// Each held listing's venue (MIC), as last seen by [`FeedSymbology::feed_symbol_of`].
    venues: Mutex<HashMap<i64, String>>,
    /// What each line last said of its venue's entitlement, and on which
    /// connection. Kept across quote sessions on that connection, so a
    /// restart does not judge a venue on the first of its lines to tick (a
    /// delayed one before the realtime one); another connection starts afresh.
    states: Mutex<LineStates>,
}

/// The lines' states, and which connection they were seen on.
#[derive(Default)]
struct LineStates {
    connection: Option<String>,
    lines: HashMap<i64, LineState>,
}

/// The broken farms, and which connection (client) reported them.
#[derive(Default)]
struct Farms {
    client: usize,
    broken: BTreeSet<String>,
}

impl IbkrQuotes {
    pub fn new(client: ClientFn, connection: ConnectionFn, listings: Arc<Listings>, lines: Arc<LineBook>) -> Self {
        Self { client, connection, listings, lines, farms: Mutex::default(), venues: Mutex::default(), states: Mutex::default() }
    }

    /// On the process-wide client (and its connection), listings and line book.
    pub fn process_wide() -> Self {
        Self::new(process_client(), Arc::new(any_live_connection), listings(), lines())
    }

    /// Line `id` now says `state` on `connection` (the session's): report
    /// its venue's level, judged on the session's lines (`current`). The
    /// registry keeps only changes.
    fn observe(&self, connection: &str, id: i64, state: LineState, current: impl Fn(i64) -> bool) {
        let lines: Vec<(String, LineState)> = {
            let mut states = self.states.lock().unwrap();
            states.lines.insert(id, state);
            let venues = self.venues.lock().unwrap();
            let Some(venue) = venues.get(&id) else { return };
            states
                .lines
                .iter()
                .filter(|(i, _)| current(**i) && venues.get(*i) == Some(venue))
                .map(|(_, s)| (venue.clone(), *s))
                .collect()
        };
        for (venue, level, reason) in venue_levels(&lines) {
            let o = Observation { connection: connection.to_string(), product: SOURCE_CODE, venue, level, reason, at: chrono::Utc::now() };
            let (venue, level) = (o.venue.clone(), o.level);
            if observations().report(o) {
                info!(%connection, %venue, level = level.as_str(), "IBKR quotes: market data entitlement observed");
            }
        }
    }

    /// See [`unsubscribed_reason`]; this feed's own book.
    pub fn unsubscribed_reason(&self, instrument_id: i64) -> Option<String> {
        self.lines.reason(instrument_id)
    }

    /// See [`line_refusal`]; this feed's own book.
    pub fn line_refusal(&self, instrument_id: i64) -> Option<LineRefusal> {
        self.lines.refusal(instrument_id)
    }

    /// Open a line for each of `wanted` (instrument id → priority) not yet
    /// open, best priority first (then by id). An open one only takes its new
    /// priority. At the cap a listing takes the line of the worst open one
    /// when strictly better, else it is refused for the cap; either way the
    /// one left without a line is kept to retry when a line frees up. Lines
    /// IBKR refused this session are not retried.
    ///
    /// Each line's stream ends with `(id, None)`, so a line IBKR ends without
    /// a word (a reconnect resets every subscription) is seen, not dropped.
    async fn open(&self, client: &dyn TwsClient, wanted: BTreeMap<i64, Priority>, s: &mut LineSet) -> Result<(), ProviderError> {
        let mut todo: Vec<(Priority, i64)> = Vec::new();
        for (id, p) in wanted {
            if let Some(line) = s.open.get_mut(&id) {
                line.priority = p;
            } else if !s.refused.contains(&id) {
                todo.push((p, id));
            }
        }
        todo.sort_unstable();
        for (p, id) in todo {
            let Lookup::Known(l) = self.listings.get(id) else {
                // No contract (any more): nothing to retry, no limit to show.
                if s.capped.remove(&id).is_some() {
                    self.lines.forget(id);
                }
                continue;
            };
            if s.open.len() >= IBKR_MAX_LINES {
                let Some((victim, was)) = s.victim(p) else {
                    s.capped.insert(id, p);
                    self.lines.refuse(id, None, LINE_LIMIT_REASON);
                    continue;
                };
                info!(instrument = id, priority = ?p, bumped = victim, bumped_priority = ?was, "IBKR quotes: line limit; a better listing takes a line");
                s.cancel(victim).await;
                s.capped.insert(victim, was);
                self.lines.refuse(victim, None, LINE_LIMIT_REASON);
            }
            match client.quote_stream(l.con_id, l.sec_type, &l.exchange).await {
                Ok(line) => {
                    let (abort, registration) = AbortHandle::new_pair();
                    let slot: Slot = Arc::new(Mutex::new(Some(line.ticks)));
                    s.streams.push(Abortable::new(line_stream(id, slot.clone()), registration));
                    s.open.insert(id, OpenLine { priority: p, slot, abort, cancel: line.cancel });
                    s.capped.remove(&id);
                    self.lines.forget(id);
                }
                Err(TwsError::NotConnected) => return Err(ProviderError::Request("IBKR gateway disconnected".into())),
                Err(e) => warn!(instrument = id, con_id = l.con_id, error = %e, "IBKR quotes: no line for this listing"),
            }
        }
        Ok(())
    }

    /// Bring the trade streams to [`trade_picks`]: cancel those no longer
    /// picked (each awaited), then open the newly picked.
    async fn retrade(&self, client: &dyn TwsClient, lines: Vec<(i64, Priority)>, watched: &Watched, t: &mut TradeSet) -> Result<(), ProviderError> {
        let excluded: BTreeSet<i64> = t.refused.union(&t.deferred).copied().collect();
        let mut picks = trade_picks(lines.iter().copied(), watched, &excluded);
        let gone: Vec<i64> = t.open.keys().filter(|id| !picks.contains(id)).copied().collect();
        if !gone.is_empty() && !t.deferred.is_empty() {
            // One of ours frees up: the deferred may try again.
            t.deferred.clear();
            picks = trade_picks(lines.into_iter(), watched, &t.refused);
        }
        for id in gone {
            t.cancel(id).await;
        }
        for id in picks {
            if t.open.contains_key(&id) {
                continue;
            }
            let Lookup::Known(l) = self.listings.get(id) else { continue };
            match client.trade_stream(l.con_id, l.sec_type, &l.exchange).await {
                Ok(line) => {
                    let (abort, registration) = AbortHandle::new_pair();
                    let slot: TradeSlot = Arc::new(Mutex::new(Some(line.trades)));
                    t.streams.push(Abortable::new(line_stream(id, slot.clone()), registration));
                    t.open.insert(id, (slot, abort, line.cancel));
                    t.signal(id, true);
                    info!(instrument = id, "IBKR quotes: trade stream open");
                }
                Err(TwsError::NotConnected) => return Err(ProviderError::Request("IBKR gateway disconnected".into())),
                Err(e) => {
                    warn!(instrument = id, con_id = l.con_id, error = %e, "IBKR quotes: no trade stream for this listing");
                    t.refused.insert(id);
                }
            }
        }
        Ok(())
    }

    /// Apply mid-session changes: cancel the lines of listings nobody wants
    /// any more, then open new ones and retry the capped (priorities may have
    /// moved, or a line freed up).
    async fn change(&self, client: &dyn TwsClient, changes: SymbolChanges, s: &mut LineSet) -> Result<(), ProviderError> {
        for id in &changes.removed {
            s.cancel(*id).await;
            s.capped.remove(id);
            s.refused.remove(id);
            self.lines.forget(*id);
        }
        let mut wanted = s.capped.clone();
        wanted.extend(changes.added.into_values().filter(|(id, _)| !changes.removed.contains(id)));
        self.open(client, wanted, s).await
    }
}

impl DataProvider for IbkrQuotes {
    fn code(&self) -> &'static str {
        SOURCE_CODE
    }
}

impl FeedSymbology for IbkrQuotes {
    /// No catalog-wide filter: coverage is per listing ([`Self::feed_symbol_of`]).
    fn candidates(&self) -> InstrumentFilter {
        InstrumentFilter::default()
    }

    /// A symbol alone names no IBKR contract.
    fn to_feed_symbol(&self, _symbol: &str) -> Option<String> {
        None
    }

    /// The conId, for a listing on a venue IBKR relays that has an IBKR contract.
    fn feed_symbol_of(&self, i: &InstrumentRef) -> Option<String> {
        let venue = i.venue.as_deref().filter(|v| exchanges::relays(v))?;
        match self.listings.get(i.id) {
            Lookup::Known(l) => {
                self.venues.lock().unwrap().insert(i.id, venue.to_string());
                Some(l.con_id.to_string())
            }
            _ => None,
        }
    }
}

impl IbkrQuotes {
    /// One quote session; its trade streams live in `t`, which the caller
    /// closes however this ends.
    async fn run_lines(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        live: &LiveSink,
        t: &mut TradeSet,
    ) -> Result<(), ProviderError> {
        let client = (self.client)().ok_or_else(|| ProviderError::Request("no IBKR gateway connected".into()))?;
        // The connection this session's lines are of, fixed with the client:
        // another connection coming up mid-session is not this one. Unknown →
        // the session reports no observations.
        let connection = (self.connection)();
        let mut events = client.events();
        // Another connection than the one that reported the broken farms: it
        // announces its own farms afresh.
        let client_id = Arc::as_ptr(&client) as *const () as usize;
        {
            let mut farms = self.farms.lock().unwrap();
            if farms.client != client_id {
                *farms = Farms { client: client_id, broken: BTreeSet::new() };
            }
        }
        self.lines.clear();
        // Lines of listings no longer held, or seen on another connection,
        // say nothing any more.
        let held: BTreeSet<i64> = symbols.values().map(|(id, _)| *id).collect();
        {
            let mut states = self.states.lock().unwrap();
            if states.connection != connection {
                *states = LineStates { connection: connection.clone(), lines: HashMap::new() };
            }
            states.lines.retain(|id, _| held.contains(id));
        }
        self.venues.lock().unwrap().retain(|id, _| held.contains(id));
        let mut s = LineSet::default();
        self.open(client.as_ref(), symbols.into_values().collect(), &mut s).await?;
        // Who watches what, for the trade streams; a host that does not say
        // watches nothing.
        let mut watched_rx = live.watched();
        let mut watched: Watched = watched_rx.as_mut().map(|w| w.borrow_and_update().clone()).unwrap_or_default();
        self.retrade(client.as_ref(), s.priorities(), &watched, t).await?;
        let farms_broken = || !self.farms.lock().unwrap().broken.is_empty();
        if farms_broken() {
            health.on_reconnecting(FARM_BROKEN);
            info!(lines = s.open.len(), "IBKR quotes: lines open, a market data farm is still broken");
        } else {
            health.on_connected();
            info!(lines = s.open.len(), "IBKR quotes: live");
        }

        // What each line said this session: an observation is due when it
        // first says it, or says otherwise (not on every tick).
        let mut said: HashMap<i64, LineState> = HashMap::new();
        let mut adds_open = true;
        let mut events_open = true;
        // IB Gateway reported (1100) it lost IBKR and has not said it is back.
        let mut lost = false;
        let mut check = tokio::time::interval(CONNECTED_CHECK);
        loop {
            tokio::select! {
                changes = add_rx.recv(), if adds_open => match changes {
                    Some(changes) => {
                        self.change(client.as_ref(), changes, &mut s).await?;
                        self.retrade(client.as_ref(), s.priorities(), &watched, t).await?;
                    }
                    // Driver gone; nothing more will be added, but keep streaming.
                    None => adds_open = false,
                },
                r = async { watched_rx.as_mut().expect("guarded").changed().await }, if watched_rx.is_some() => match r {
                    Ok(()) => {
                        watched = watched_rx.as_mut().expect("guarded").borrow_and_update().clone();
                        t.deferred.clear();
                        self.retrade(client.as_ref(), s.priorities(), &watched, t).await?;
                    }
                    // The host is gone: keep the streams as they are.
                    Err(_) => watched_rx = None,
                },
                Some((id, print)) = t.streams.next(), if !t.streams.is_empty() => match print {
                    Some(TwsTrade::Print { price, size, time }) => {
                        live.send(MarketEvent::Trade(Trade { instrument_id: id, price, size, aggressor: None, ts: time, source_code: SOURCE_CODE }));
                    }
                    // Cancelled meanwhile: nothing ended.
                    None if !t.open.contains_key(&id) => {}
                    ended => {
                        let (code, message) = match ended {
                            Some(TwsTrade::Ended { code, message }) => (code, message),
                            _ => (None, "stream ended".to_string()),
                        };
                        warn!(instrument = id, ?code, %message, "IBKR quotes: IBKR ended this trade stream");
                        t.ended(id, code);
                        self.retrade(client.as_ref(), s.priorities(), &watched, t).await?;
                    }
                },
                Some((id, tick)) = s.streams.next(), if !s.streams.is_empty() => match tick {
                    // Not an open line (refused or cancelled meanwhile): nothing ended.
                    None if !s.open.contains_key(&id) => {}
                    None => return Err(ProviderError::Request(format!("IBKR ended the line of instrument {id}; resubscribing"))),
                    // Any coded error bound to the line (354, 10197, 101 max
                    // tickers, 100 message rate, …) refuses that line only;
                    // ending the session would bring the same error back on
                    // every line, forever.
                    Some(TwsTick::Ended { code: Some(code), message }) => {
                        warn!(instrument = id, code, %message, "IBKR quotes: IBKR refused this line");
                        // IBKR ended it: dropped, no cancel.
                        let priority = s.ended(id);
                        self.lines.refuse(id, Some(code), refusal_reason(code, &message));
                        if code == TICKER_LIMIT {
                            // IBKR's own line limit: retried like ours when a
                            // line frees up, not now (it would only be refused again).
                            if let Some(p) = priority {
                                s.capped.insert(id, p);
                            }
                            self.retrade(client.as_ref(), s.priorities(), &watched, t).await?;
                            continue;
                        }
                        s.refused.insert(id);
                        if let Some(conn) = &connection {
                            let now = LineState::Refused { code };
                            if said.insert(id, now) != Some(now) {
                                self.observe(conn, id, now, |i| s.known(i));
                            }
                        }
                        // Its slot is free: a capped listing may take it.
                        let capped = s.capped.clone();
                        self.open(client.as_ref(), capped, &mut s).await?;
                        self.retrade(client.as_ref(), s.priorities(), &watched, t).await?;
                    }
                    Some(TwsTick::Ended { code: None, message }) => {
                        return Err(ProviderError::Request(format!("IBKR ended the line of instrument {id} ({message}); resubscribing")));
                    }
                    Some(tick) => {
                        if !lost && !farms_broken() {
                            health.on_check();
                        }
                        let line = s.ticks.entry(id).or_default();
                        if !line.apply(tick) {
                            continue;
                        }
                        let (delayed, quote) = (line.delayed, line.quote(id));
                        if let Some(conn) = &connection {
                            let now = LineState::Live { delayed };
                            if said.insert(id, now) != Some(now) {
                                self.observe(conn, id, now, |i| s.known(i));
                            }
                        }
                        let Some(quote) = quote else { continue };
                        health.on_event();
                        if out.send(quote).await.is_err() {
                            warn!("IBKR quotes: mark router gone, ending session");
                            return Ok(());
                        }
                    }
                },
                ev = events.recv(), if events_open => match ev {
                    Ok(TwsEvent::Disconnected) => {
                        // a new connection re-announces its farms
                        self.farms.lock().unwrap().broken.clear();
                        return Err(ProviderError::Request("IBKR gateway disconnected".into()));
                    }
                    // Connectivity restored but market data lost: every line is gone.
                    Ok(TwsEvent::Error { order_id: None, code: 1101, .. }) => {
                        return Err(ProviderError::Request("IBKR reconnected and dropped market data (1101); resubscribing".into()));
                    }
                    // IB Gateway lost IBKR: lines are silent until it is back.
                    Ok(TwsEvent::Error { order_id: None, code: 1100, .. }) => {
                        lost = true;
                        health.on_reconnecting(GATEWAY_LOST);
                    }
                    // Back with data kept: the lines carry on.
                    Ok(TwsEvent::Error { order_id: None, code: 1102, .. }) if lost => {
                        lost = false;
                        if !farms_broken() {
                            health.on_connected();
                        }
                    }
                    // A market data farm is broken: the socket is up but lines
                    // on that farm are silent, so this is no live stream.
                    Ok(TwsEvent::Error { code: 2103, message, .. }) => {
                        warn!(%message, "IBKR quotes: market data farm broken");
                        self.farms.lock().unwrap().broken.insert(farm_of(&message));
                        health.on_reconnecting(FARM_BROKEN);
                    }
                    // That farm is OK again (2104/2106), or inactive but available
                    // on demand (2108); with none broken, live as a new session
                    // (on_connected resets connected_since: no quiet book across the outage).
                    Ok(TwsEvent::Error { code: 2104 | 2106 | 2108, message, .. }) if farms_broken() => {
                        let mut farms = self.farms.lock().unwrap();
                        farms.broken.remove(&farm_of(&message));
                        let none = farms.broken.is_empty();
                        drop(farms);
                        if none && !lost {
                            info!(%message, "IBKR quotes: market data farms OK again");
                            health.on_connected();
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => events_open = false,
                },
                _ = check.tick() => {
                    if !client.connected() {
                        return Err(ProviderError::Request("IBKR gateway disconnected".into()));
                    }
                    if !lost && !farms_broken() {
                        health.on_check();
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl LiveQuoteFeed for IbkrQuotes {
    async fn run_session(
        &self,
        symbols: HashMap<String, (i64, Priority)>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolChanges>,
        health: &dyn FeedHealth,
        live: &LiveSink,
    ) -> Result<(), ProviderError> {
        let mut t = TradeSet::new(live.clone());
        let r = self.run_lines(symbols, out, add_rx, health, live, &mut t).await;
        t.close_all().await;
        r
    }
}

// ---------------------------------------------------------------------------
// Closes
// ---------------------------------------------------------------------------

/// IBKR's historical-data pacing, kept on this side so IBKR never answers
/// with a pacing violation: at most [`HISTORY_MAX_REQUESTS`] per 10 minutes,
/// and no identical request (same contract and session) within 15 s.
#[derive(Default)]
pub(crate) struct Pacer {
    sent: VecDeque<Instant>,
    /// The part of `sent` that was bar history.
    bar_sent: VecDeque<Instant>,
    last: HashMap<PaceKey, Instant>,
}

/// What makes two history requests identical to IBKR: contract, kind of
/// request (0 = daily close, 1 = 1m, 2 = 1h, 3 = 1D bars), and the requested
/// window (bars: start and end in Unix seconds; a close: its session's day
/// number and 0).
pub(crate) type PaceKey = (i64, u8, i64, i64);

/// The [`PaceKey`] of a daily-close request for `session`.
pub(crate) fn close_key(con_id: i64, session: NaiveDate) -> PaceKey {
    (con_id, 0, session.num_days_from_ce() as i64, 0)
}

/// The pacer every history source of the process shares, so closes and bars
/// together never exceed IBKR's limit.
pub(crate) type SharedPacer = Arc<Mutex<Pacer>>;

fn process_pacer() -> SharedPacer {
    static PACER: OnceLock<SharedPacer> = OnceLock::new();
    PACER.get_or_init(Default::default).clone()
}

impl Pacer {
    /// Admit a request for `key` at `now`, or say how long until one may go.
    pub(crate) fn admit(&mut self, key: PaceKey, now: Instant) -> Result<(), Duration> {
        self.admit_as(key, now, false)
    }

    /// Like [`Pacer::admit`] for bar history, which may use at most
    /// [`HISTORY_BAR_REQUESTS`] of the window, leaving the rest to closes.
    pub(crate) fn admit_bar(&mut self, key: PaceKey, now: Instant) -> Result<(), Duration> {
        self.admit_as(key, now, true)
    }

    fn admit_as(&mut self, key: PaceKey, now: Instant, bar: bool) -> Result<(), Duration> {
        while self.bar_sent.front().is_some_and(|t| now.duration_since(*t) >= HISTORY_WINDOW) {
            self.bar_sent.pop_front();
        }
        while self.sent.front().is_some_and(|t| now.duration_since(*t) >= HISTORY_WINDOW) {
            self.sent.pop_front();
        }
        self.last.retain(|_, t| now.duration_since(*t) < HISTORY_IDENTICAL_GAP);
        if let Some(t) = self.last.get(&key) {
            return Err(HISTORY_IDENTICAL_GAP - now.duration_since(*t));
        }
        if self.sent.len() >= HISTORY_MAX_REQUESTS {
            let oldest = *self.sent.front().expect("full window has a front");
            return Err(HISTORY_WINDOW - now.duration_since(oldest));
        }
        if bar && self.bar_sent.len() >= HISTORY_BAR_REQUESTS {
            let oldest = *self.bar_sent.front().expect("full bar window has a front");
            return Err(HISTORY_WINDOW - now.duration_since(oldest));
        }
        self.sent.push_back(now);
        if bar {
            self.bar_sent.push_back(now);
        }
        self.last.insert(key, now);
        Ok(())
    }
}

/// Official closes from IBKR's daily bars (futures: settlement, see
/// [`super::client::close_kind`]).
pub struct IbkrCloses {
    client: ClientFn,
    listings: Arc<Listings>,
    pacer: SharedPacer,
    /// (conId, session) IBKR had no bar for (an option that did not trade):
    /// answered `None` from here, not asked again every retry.
    no_bar: Mutex<BTreeSet<(i64, NaiveDate)>>,
}

/// How long a no-bar answer is remembered, in days past its session.
const NO_BAR_DAYS: i64 = 7;

impl IbkrCloses {
    pub fn new(client: ClientFn, listings: Arc<Listings>) -> Self {
        Self::with_pacer(client, listings, SharedPacer::default())
    }

    fn with_pacer(client: ClientFn, listings: Arc<Listings>, pacer: SharedPacer) -> Self {
        Self { client, listings, pacer, no_bar: Mutex::default() }
    }

    /// On the process-wide client, listings and history pacing.
    pub fn process_wide() -> Self {
        Self::with_pacer(process_client(), listings(), process_pacer())
    }
}

#[async_trait::async_trait]
impl CloseSource for IbkrCloses {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn close(&self, inst: &InstrumentRef, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, String> {
        if !inst.venue.as_deref().is_some_and(exchanges::relays) {
            return Ok(None);
        }
        let l = match self.listings.resolve(inst.id).await? {
            Lookup::Known(l) => l,
            Lookup::Unknown => return Ok(None),
            Lookup::NotLoaded => return Err("IBKR listings not loaded yet".into()),
        };
        let key = (l.con_id, session);
        if self.no_bar.lock().unwrap().contains(&key) {
            return Ok(None);
        }
        let client = (self.client)().ok_or("no IBKR gateway connected")?;
        if let Err(wait) = self.pacer.lock().unwrap().admit(close_key(l.con_id, session), Instant::now()) {
            return Err(format!("IBKR history pacing: next request in {}s", wait.as_secs().max(1)));
        }
        let close = client.daily_close(l.con_id, l.sec_type, &l.exchange, session).await.map_err(|e| e.to_string())?;
        if close.is_none() {
            let mut no_bar = self.no_bar.lock().unwrap();
            no_bar.retain(|(_, d)| (session - *d).num_days() <= NO_BAR_DAYS);
            no_bar.insert(key);
        }
        Ok(close)
    }
}

// ---------------------------------------------------------------------------
// Bar history
// ---------------------------------------------------------------------------

/// Bar history from IBKR's historical data, on the same pacing as the closes.
pub struct IbkrBars {
    client: ClientFn,
    listings: Arc<Listings>,
    pacer: SharedPacer,
}

/// The longest a bar request waits for a pacing slot. A chart request must
/// not hang: past this, what was fetched is returned and the rest is asked
/// for again later (see [`FetchError`]).
const BAR_PACING_WAIT: Duration = Duration::from_secs(5);

/// Consecutive empty answers (no bars, or IBKR's "HMDS query returned no
/// data") after which older history is taken not to exist: newest-first, an
/// empty month of hours or a year of days is the start of the listing's
/// history; for minutes, four empty days (a long weekend plus a holiday) are.
fn empty_run_ends(tier: BarTier) -> usize {
    match tier {
        BarTier::M1 => 4,
        BarTier::H1 | BarTier::D1 => 1,
    }
}

/// Whether IBKR answered "no data" (error 162, "HMDS query returned no data"),
/// which is an empty answer, not a failure. Other 162s (a pacing violation) are failures.
fn no_data(e: &TwsError) -> bool {
    matches!(e, TwsError::Api { code: 162, message } if message.to_ascii_lowercase().contains("no data"))
}

impl IbkrBars {
    pub(crate) fn new(client: ClientFn, listings: Arc<Listings>, pacer: SharedPacer) -> Self {
        Self { client, listings, pacer }
    }

    /// On the process-wide client, listings and history pacing.
    pub fn process_wide() -> Self {
        Self::new(process_client(), listings(), process_pacer())
    }

    /// Wait for the pacer to admit a request for `key`, at most
    /// [`BAR_PACING_WAIT`]; else how long until it would.
    async fn paced(&self, key: PaceKey) -> Result<(), Duration> {
        let deadline = tokio::time::Instant::now() + BAR_PACING_WAIT;
        loop {
            let now = tokio::time::Instant::now();
            let wait = self.pacer.lock().unwrap().admit_bar(key, now.into_std());
            match wait {
                Ok(()) => return Ok(()),
                Err(wait) if now + wait <= deadline => tokio::time::sleep(wait).await,
                Err(wait) => return Err(wait),
            }
        }
    }
}

/// The request windows for `[from, to)`, newest first: one for daily bars
/// (IBKR takes a duration in years), else [`request_chunks`].
fn ibkr_chunks(tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut chunks = if tier == BarTier::D1 { vec![(from, to)] } else { request_chunks(tier, from, to) };
    chunks.reverse();
    chunks
}

#[async_trait::async_trait]
impl BarSource for IbkrBars {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    /// Asks newest first, so a stop (a failure, or pacing) keeps the newest
    /// bars and says from where on they are complete; a run of empty answers
    /// ends the listing's history (see [`empty_run_ends`]).
    async fn bars(&self, inst: &InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, FetchError> {
        if !inst.venue.as_deref().is_some_and(exchanges::relays) {
            return Ok(Vec::new());
        }
        let l = match self.listings.resolve(inst.id).await? {
            Lookup::Known(l) => l,
            Lookup::Unknown => return Ok(Vec::new()),
            Lookup::NotLoaded => return Err("IBKR listings not loaded yet".into()),
        };
        let client = (self.client)().ok_or("no IBKR gateway connected")?;
        let kind = match tier {
            BarTier::M1 => 1,
            BarTier::H1 => 2,
            BarTier::D1 => 3,
        };
        // IBKR's hourly bars open at session offsets, so for H1 it is asked for
        // 30-minute bars (see `TwsClient::historical_bars`) that are summed into
        // UTC hours below.
        let finish = |got: BTreeMap<DateTime<Utc>, Bar>, lo: DateTime<Utc>| -> Vec<Bar> {
            let bars: Vec<Bar> = got.into_values().collect();
            if tier == BarTier::H1 {
                aggregate(BarSize::H1, &bars).into_iter().filter(|b| b.open_time >= lo && b.open_time < to).collect()
            } else {
                bars
            }
        };
        let mut got: BTreeMap<DateTime<Utc>, Bar> = BTreeMap::new();
        // Answered so far: [answered_from, to).
        let mut answered_from = to;
        let mut empty_run = 0;
        for (start, end) in ibkr_chunks(tier, from, to) {
            let stop = |message: String, got: BTreeMap<DateTime<Utc>, Bar>| {
                let covered = (answered_from < to).then_some((answered_from, to));
                FetchError::partial(message, finish(got, answered_from), covered)
            };
            if let Err(wait) = self.paced((l.con_id, kind, start.timestamp(), end.timestamp())).await {
                return Err(stop(format!("IBKR history pacing: next request in {}s", wait.as_secs().max(1)), got));
            }
            let page = match client.historical_bars(l.con_id, l.sec_type, &l.exchange, tier, start, end).await {
                Ok(page) => page,
                Err(e) if no_data(&e) => Vec::new(),
                Err(e) => return Err(stop(e.to_string(), got)),
            };
            answered_from = start;
            let before = got.len();
            for b in page.into_iter().filter(|b| b.time >= from && b.time < to) {
                got.entry(b.time).or_insert(Bar {
                    open_time: b.time,
                    open: b.open,
                    high: b.high,
                    low: b.low,
                    close: b.close,
                    volume: b.volume,
                    origin: BarOrigin::Venue,
                    product: SOURCE_CODE.to_string(),
                });
            }
            empty_run = if got.len() == before { empty_run + 1 } else { 0 };
            if empty_run >= empty_run_ends(tier) {
                break;
            }
        }
        Ok(finish(got, from))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::NaiveDate;
    use dataprovider::{InstrumentRef, Quote};
    use tokio::sync::mpsc;

    use super::*;
    use crate::connectors::ibkr_tws::client::{FakeTws, SecType, TickField, TwsClient, TwsEvent, TwsTick};
    use crate::md::closes::{CloseKind, CloseSource};
    use crate::md::MarketDataGateway;
    use crate::stream_health::{StreamHealthRegistry, StreamKind};
    use crate::stream_supervisor::Session;

    const AAPL: i64 = 265598;
    const ESZ6: i64 = 495512563;

    fn inst(id: i64, symbol: &str, class: &str, venue: &str) -> InstrumentRef {
        InstrumentRef { id, symbol: symbol.into(), instrument_class: Some(class.into()), asset_class: None, venue: Some(venue.into()) }
    }

    fn stk(con_id: i64) -> IbkrListing {
        IbkrListing { con_id, sec_type: SecType::Stk, exchange: "SMART".into() }
    }

    fn fut(con_id: i64) -> IbkrListing {
        IbkrListing { con_id, sec_type: SecType::Fut, exchange: "CME".into() }
    }

    /// A feed on `fake` that knows `listings`, with its own line book, on no
    /// known connection (it reports no observations).
    fn rig(listings: Vec<(i64, IbkrListing)>) -> (Arc<FakeTws>, Arc<IbkrQuotes>, Arc<Listings>) {
        rig_on(listings, None)
    }

    /// [`rig`] on the IBKR connection `connection`.
    fn rig_on(listings: Vec<(i64, IbkrListing)>, connection: Option<&str>) -> (Arc<FakeTws>, Arc<IbkrQuotes>, Arc<Listings>) {
        let connection = connection.map(str::to_string);
        rig_with(listings, Arc::new(move || connection.clone()))
    }

    /// [`rig`] on whichever connection `connection` names when asked.
    fn rig_with(listings: Vec<(i64, IbkrListing)>, connection: ConnectionFn) -> (Arc<FakeTws>, Arc<IbkrQuotes>, Arc<Listings>) {
        let fake = Arc::new(FakeTws::new());
        let dir = Arc::new(Listings::default());
        dir.replace(listings.into_iter().collect());
        let client = fake.clone();
        let feed = Arc::new(IbkrQuotes::new(
            Arc::new(move || Some(client.clone() as Arc<dyn TwsClient>)),
            connection,
            dir.clone(),
            Arc::new(LineBook::default()),
        ));
        (fake, feed, dir)
    }

    /// A connection fn the test switches.
    fn switchable(code: &str) -> (Arc<Mutex<Option<String>>>, ConnectionFn) {
        let now = Arc::new(Mutex::new(Some(code.to_string())));
        let read = now.clone();
        (now, Arc::new(move || read.lock().unwrap().clone()))
    }

    /// LIVE coming up while a session runs on PAPER's client does not make
    /// PAPER's lines LIVE's observations.
    #[tokio::test]
    async fn observations_stay_with_the_sessions_connection() {
        const PAPER: &str = "IBKR_TWS-TEST-stay-PAPER";
        const LIVE: &str = "IBKR_TWS-TEST-stay-LIVE";
        let (now, conn) = switchable(PAPER);
        let (fake, feed, _) = rig_with(vec![(1, stk(AAPL))], conn);
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        fake.tick(AAPL, TwsTick::Value { field: TickField::Last, value: 100.0, delayed: true });
        while next(&mut quotes).await.last != Some(100.0) {}
        *now.lock().unwrap() = Some(LIVE.into());
        fake.tick(AAPL, TwsTick::DataType { delayed: false });
        fake.tick(AAPL, val(TickField::Last, 101.0));
        while next(&mut quotes).await.last != Some(101.0) {}
        assert_eq!(observed(PAPER), vec![Level::Delayed, Level::Realtime]);
        assert_eq!(observed(LIVE), Vec::<Level>::new());
    }

    /// A session on another connection judges a venue on its own lines only,
    /// not on what the previous connection's lines said.
    #[tokio::test]
    async fn a_new_connection_starts_from_no_line_states() {
        const PAPER: &str = "IBKR_TWS-TEST-reset-PAPER";
        const LIVE: &str = "IBKR_TWS-TEST-reset-LIVE";
        const MSFT: i64 = 272093;
        let (now, conn) = switchable(PAPER);
        let (fake, feed, _) = rig_with(vec![(1, stk(AAPL)), (2, stk(MSFT))], conn);
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "MSFT", "SPOT", "XNAS")]);
        lines_open(&fake, 2).await;
        fake.tick(MSFT, val(TickField::Last, 400.0));
        while next(&mut quotes).await.last != Some(400.0) {}
        assert_eq!(observed(PAPER), vec![Level::Realtime]);
        // LIVE takes over: a new session on its client.
        *now.lock().unwrap() = Some(LIVE.into());
        let _ = fake.events_tx.send(TwsEvent::Disconnected);
        until("resubscribed", || opened(&fake, AAPL) == 2 && opened(&fake, MSFT) == 2).await;
        fake.tick(AAPL, TwsTick::Value { field: TickField::Last, value: 190.0, delayed: true });
        while next(&mut quotes).await.last != Some(190.0) {}
        assert_eq!(observed(LIVE), vec![Level::Delayed], "PAPER's realtime MSFT line says nothing of LIVE");
    }

    /// No connection known at session start: nothing reported, and the
    /// line's state is not taken as reported either.
    #[tokio::test]
    async fn a_change_without_a_connection_is_reported_by_the_next_session() {
        const CONN: &str = "IBKR_TWS-TEST-late-connection";
        let now = Arc::new(Mutex::new(None::<String>));
        let read = now.clone();
        let (fake, feed, _) = rig_with(vec![(1, stk(AAPL))], Arc::new(move || read.lock().unwrap().clone()));
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        fake.tick(AAPL, TwsTick::Value { field: TickField::Last, value: 100.0, delayed: true });
        while next(&mut quotes).await.last != Some(100.0) {}
        *now.lock().unwrap() = Some(CONN.into());
        let _ = fake.events_tx.send(TwsEvent::Disconnected);
        until("resubscribed", || opened(&fake, AAPL) == 2).await;
        fake.tick(AAPL, TwsTick::Value { field: TickField::Last, value: 101.0, delayed: true });
        while next(&mut quotes).await.last != Some(101.0) {}
        assert_eq!(observed(CONN), vec![Level::Delayed]);
    }

    #[test]
    fn venue_levels_take_the_best_line() {
        let lines = [
            ("XNAS".to_string(), LineState::Live { delayed: true }),
            ("XNAS".to_string(), LineState::Live { delayed: false }),
            ("XCME".to_string(), LineState::Live { delayed: true }),
            ("XEUR".to_string(), LineState::Refused { code: 354 }),
            ("ARCX".to_string(), LineState::Refused { code: 10197 }),
        ];
        let mut got: Vec<(String, Level)> = venue_levels(&lines).into_iter().map(|(v, l, _)| (v, l)).collect();
        got.sort();
        assert_eq!(
            got,
            vec![("XCME".into(), Level::Delayed), ("XEUR".into(), Level::None), ("XNAS".into(), Level::Realtime)],
            "ARCX (competing session) says nothing of the entitlement"
        );
        let mixed = [("XEUR".to_string(), LineState::Refused { code: 10168 }), ("XEUR".to_string(), LineState::Refused { code: 101 })];
        assert!(venue_levels(&mixed).is_empty(), "not every line refused for the subscription: no observation");
        assert_eq!(venue_levels(&[("XEUR".to_string(), LineState::Refused { code: 10168 })])[0].1, Level::None);
    }

    /// The observations of `connection` reported so far (registry order).
    fn observed(connection: &str) -> Vec<Level> {
        crate::md::plans::observations()
            .pending()
            .into_iter()
            .filter(|o| o.connection == connection && o.product == SOURCE_CODE && o.venue == "XNAS")
            .map(|o| o.level)
            .collect()
    }

    #[tokio::test]
    async fn one_observation_per_change() {
        const CONN: &str = "IBKR_TWS-TEST-one_observation_per_change";
        let (fake, feed, _) = rig_on(vec![(1, stk(AAPL))], Some(CONN));
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        fake.tick(AAPL, TwsTick::DataType { delayed: true });
        for i in 0..50 {
            fake.tick(AAPL, TwsTick::Value { field: TickField::Last, value: 100.0 + i as f64, delayed: true });
        }
        for _ in 0..50 {
            assert!(next(&mut quotes).await.delayed);
        }
        assert_eq!(observed(CONN), vec![Level::Delayed], "a delayed line ticking: one observation");

        fake.tick(AAPL, TwsTick::DataType { delayed: false });
        fake.tick(AAPL, val(TickField::Last, 200.0));
        while next(&mut quotes).await.last != Some(200.0) {}
        assert_eq!(observed(CONN), vec![Level::Delayed, Level::Realtime]);

        // A reconnect: the session restarts and the line comes back realtime.
        let _ = fake.events_tx.send(TwsEvent::Disconnected);
        until("resubscribed", || opened(&fake, AAPL) == 2).await;
        fake.tick(AAPL, TwsTick::DataType { delayed: false });
        fake.tick(AAPL, val(TickField::Last, 201.0));
        while next(&mut quotes).await.last != Some(201.0) {}
        assert_eq!(observed(CONN), vec![Level::Delayed, Level::Realtime], "a reconnect reports nothing new");
    }

    #[tokio::test]
    async fn a_line_refused_for_the_subscription_observes_none() {
        const CONN: &str = "IBKR_TWS-TEST-a_line_refused_for_the_subscription";
        let (fake, feed, _) = rig_on(vec![(1, stk(AAPL))], Some(CONN));
        let _quotes = run_on_gateway(feed.clone(), vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        fake.tick(AAPL, TwsTick::Ended { code: Some(354), message: "Requested market data is not subscribed".into() });
        until("refused", || feed.unsubscribed_reason(1).is_some()).await;
        assert_eq!(observed(CONN), vec![Level::None]);
    }

    async fn lines_open(fake: &FakeTws, n: usize) {
        for _ in 0..100 {
            if fake.subscribed.lock().unwrap().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("only {:?} lines opened", fake.subscribed.lock().unwrap());
    }

    async fn next(rx: &mut mpsc::Receiver<Quote>) -> Quote {
        tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.expect("no quote").unwrap()
    }

    fn val(field: TickField, value: f64) -> TwsTick {
        TwsTick::Value { field, value, delayed: false }
    }

    /// Runs `feed` on a market data gateway holding `held`: the held IBKR listings get lines.
    /// Like the supervisor, a session that ends is run again (here at once).
    fn run_on_gateway(feed: Arc<IbkrQuotes>, held: Vec<InstrumentRef>) -> mpsc::Receiver<Quote> {
        run_held(feed, held).1
    }

    fn run_held(feed: Arc<IbkrQuotes>, held: Vec<InstrumentRef>) -> (crate::md::MdHandle, mpsc::Receiver<Quote>) {
        let (md, quotes, _) = run_watched(feed, held);
        (md, quotes)
    }

    fn run_watched(feed: Arc<IbkrQuotes>, held: Vec<InstrumentRef>) -> (crate::md::MdHandle, mpsc::Receiver<Quote>, StreamHealthRegistry) {
        run_as(feed, "held", Priority::Held, held)
    }

    /// Runs `feed` on a gateway where `owner` wants `wanted` at `priority`.
    fn run_as(feed: Arc<IbkrQuotes>, owner: &str, priority: Priority, wanted: Vec<InstrumentRef>) -> (crate::md::MdHandle, mpsc::Receiver<Quote>, StreamHealthRegistry) {
        let health = StreamHealthRegistry::new();
        let registry = health.clone();
        let (md, quotes) = MarketDataGateway::new(health.clone());
        let handle = md.handle();
        handle.subscribe(owner, priority, wanted);
        let mut session = md.session(feed, health.handle("IBKR_TWS", "QUOTES", StreamKind::Feed));
        tokio::spawn(async move {
            let _md = md;
            loop {
                let _ = session.run_once().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        (handle, quotes, registry)
    }

    /// [`run_as`], also handing back the gateway's live hub (to watch listings).
    fn run_live(feed: Arc<IbkrQuotes>, owner: &str, priority: Priority, wanted: Vec<InstrumentRef>) -> (crate::md::MdHandle, crate::md::live::LiveHub) {
        let health = StreamHealthRegistry::new();
        let (md, _quotes) = MarketDataGateway::new(health.clone());
        let (handle, hub) = (md.handle(), md.live());
        handle.subscribe(owner, priority, wanted);
        let mut session = md.session(feed, health.handle("IBKR_TWS", "QUOTES", StreamKind::Feed));
        tokio::spawn(async move {
            let _keep = (md, _quotes);
            loop {
                let _ = session.run_once().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        (handle, hub)
    }

    /// Tick-by-tick trades go to at most three watched listings wanted at
    /// Viewed or better: by priority, then the most recently watched. One
    /// gives way when its last watcher leaves, its stream cancelled before
    /// the next opens; trades reach the hub as IBKR_TWS prints.
    #[tokio::test]
    async fn ibkr_tick_by_tick_capped_at_three() {
        assert_eq!(IBKR_MAX_TICK_BY_TICK, 3);
        let (fake, feed, _) = rig((1..=7).map(|id| (id, stk(1000 + id))).collect());
        let (md, hub) = run_live(feed, "view", Priority::Viewed, (1..=5).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        md.subscribe("watch", Priority::Watchlist, vec![inst(6, "S", "SPOT", "XNYS")]);
        md.subscribe("held", Priority::Held, vec![inst(7, "S", "SPOT", "XNYS")]);
        lines_open(&fake, 7).await;
        let set = |ids: &[i64]| ids.iter().map(|id| 1000 + id).collect::<BTreeSet<i64>>();
        // Nobody watches: no trade streams.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(fake.trading().is_empty());
        // A watched watchlist row never gets one; of the viewed, the newest three.
        let w6 = hub.watch(6);
        let w: Vec<_> = (1..=5).map(|id| hub.watch(id)).collect();
        until("the three newest viewed", || fake.trading() == set(&[3, 4, 5])).await;
        // Held and watched comes first, whatever the order.
        let w7 = hub.watch(7);
        until("held takes one", || fake.trading() == set(&[4, 5, 7])).await;
        drop(w7);
        until("held unwatched gives it back", || fake.trading() == set(&[3, 4, 5])).await;
        // The newest viewed leaves: its stream is cancelled before 2's opens.
        let mut w = w;
        let mut rx = hub.watch(4);
        let w5 = w.pop().unwrap();
        drop(w5);
        until("2 replaces 5", || fake.trading() == set(&[2, 3, 4])).await;
        let calls = fake.line_calls.lock().unwrap().clone();
        let at = |call: (&'static str, i64)| calls.iter().rposition(|c| *c == call).unwrap_or_else(|| panic!("no {call:?} in {calls:?}"));
        assert!(at(("cancel trades", 1005)) < at(("trades", 1002)), "cancel before open: {calls:?}");
        // A print on 4 reaches its watchers.
        let time = chrono::Utc::now();
        assert!(fake.trade(1004, crate::connectors::ibkr_tws::client::TwsTrade::Print { price: 190.5, size: 100.0, time }));
        let got = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.expect("a trade").unwrap();
        assert_eq!(
            got,
            dataprovider::MarketEvent::Trade(dataprovider::Trade { instrument_id: 4, price: 190.5, size: 100.0, aggressor: None, ts: time, source_code: SOURCE_CODE })
        );
        drop((w, w6));
    }

    fn trade_opens(fake: &FakeTws, con_id: i64) -> usize {
        fake.line_calls.lock().unwrap().iter().filter(|c| **c == ("trades", con_id)).count()
    }

    /// The next trade-stream signal a watcher sees, skipping other events.
    async fn next_signal(rx: &mut crate::md::live::Watch) -> (i64, bool) {
        loop {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.expect("a signal").unwrap() {
                dataprovider::MarketEvent::TradeStream(s) => {
                    assert_eq!(s.source_code, SOURCE_CODE);
                    return (s.instrument_id, s.open);
                }
                _ => continue,
            }
        }
    }

    /// A session that ends cancels its trade streams (awaited) and says they
    /// closed; the next session opens them again and says so.
    #[tokio::test]
    async fn trade_streams_are_cancelled_and_signalled_when_the_session_ends() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let (_md, hub) = run_live(feed, "view", Priority::Viewed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        let mut rx = hub.watch(1);
        assert_eq!(next_signal(&mut rx).await, (1, true));
        fake.events_tx.send(TwsEvent::Disconnected).unwrap();
        assert_eq!(next_signal(&mut rx).await, (1, false));
        assert_eq!(next_signal(&mut rx).await, (1, true));
        let calls = fake.line_calls.lock().unwrap().clone();
        let cancel = calls.iter().position(|c| *c == ("cancel trades", AAPL)).expect("cancelled on exit");
        let reopen = calls.iter().rposition(|c| *c == ("trades", AAPL)).unwrap();
        assert!(cancel < reopen, "{calls:?}");
        assert_eq!(trade_opens(&fake, AAPL), 2);
    }

    /// IBKR's tick-by-tick cap (10190) and an end without a code are retried
    /// on the next change to who watches; a refused subscription (10189) is not.
    #[tokio::test]
    async fn a_tick_by_tick_limit_or_uncoded_end_is_retried_on_the_next_change() {
        use crate::connectors::ibkr_tws::client::TwsTrade;
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let (_md, hub) = run_live(feed, "view", Priority::Viewed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        let mut rx = hub.watch(1);
        assert_eq!(next_signal(&mut rx).await, (1, true));
        for (n, end) in [(1, Some(10190)), (2, None)] {
            fake.trade(AAPL, TwsTrade::Ended { code: end, message: "ended".into() });
            assert_eq!(next_signal(&mut rx).await, (1, false));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(trade_opens(&fake, AAPL), n, "not retried at once after {end:?}");
            let _again = hub.watch(1);
            assert_eq!(next_signal(&mut rx).await, (1, true));
            assert_eq!(trade_opens(&fake, AAPL), n + 1);
        }
        fake.trade(AAPL, TwsTrade::Ended { code: Some(10189), message: "no tick-by-tick".into() });
        assert_eq!(next_signal(&mut rx).await, (1, false));
        let _again = hub.watch(1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(trade_opens(&fake, AAPL), 3, "a refusal is not retried this session");
    }

    fn opened(fake: &FakeTws, con_id: i64) -> usize {
        fake.subscribed.lock().unwrap().iter().filter(|c| **c == con_id).count()
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..200 {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never: {what}");
    }

    #[tokio::test]
    async fn a_line_ended_by_a_reconnect_resubscribes_the_session() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;
        // ibapi ends every subscription on a reconnect: the line just stops.
        fake.lines.lock().unwrap().remove(&AAPL);
        until("AAPL resubscribed", || opened(&fake, AAPL) == 2).await;
        until("ESZ6 resubscribed", || opened(&fake, ESZ6) == 2).await;
        fake.tick(AAPL, val(TickField::Bid, 189.5));
        fake.tick(AAPL, val(TickField::Ask, 189.52));
        assert_eq!(next(&mut quotes).await.instrument_id, 1, "quotes flow on the new line");
    }

    #[tokio::test]
    async fn connectivity_restored_with_data_lost_resubscribes() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let _quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        let _ = fake.events_tx.send(TwsEvent::Error { order_id: None, code: 1102, message: "restored, data maintained".into() });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(opened(&fake, AAPL), 1, "1102 keeps the lines");
        let _ = fake.events_tx.send(TwsEvent::Error { order_id: None, code: 1101, message: "restored, data lost".into() });
        until("resubscribed after 1101", || opened(&fake, AAPL) == 2).await;
        let _ = fake.events_tx.send(TwsEvent::Disconnected);
        until("resubscribed after a disconnect", || opened(&fake, AAPL) == 3).await;
    }

    #[tokio::test]
    async fn line_refusal_keeps_the_code() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let _quotes = run_on_gateway(feed.clone(), vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        fake.tick(AAPL, TwsTick::Ended { code: Some(354), message: "Requested market data is not subscribed".into() });
        until("reported", || feed.line_refusal(1).is_some()).await;
        let message = "IBKR: no market data subscription";
        assert_eq!(feed.line_refusal(1), Some(LineRefusal { code: Some(354), message: message.into() }));
        assert_eq!(feed.unsubscribed_reason(1).as_deref(), Some(message));
    }

    #[test]
    fn line_limit_refusal_has_no_code() {
        let book = LineBook::default();
        book.refuse(7, None, LINE_LIMIT_REASON);
        assert_eq!(book.refusal(7), Some(LineRefusal { code: None, message: LINE_LIMIT_REASON.into() }));
    }

    #[test]
    fn a_long_ibkr_message_is_capped_on_a_char_boundary() {
        let long = "é".repeat(500);
        let why = refusal_reason(101, &long);
        assert_eq!(why, format!("IBKR refused the line (101): {}", "é".repeat(MAX_REFUSAL_TEXT)));
    }

    #[tokio::test]
    async fn a_refused_line_is_reported_and_frees_its_slot() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let mut quotes = run_on_gateway(feed.clone(), vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;
        fake.tick(ESZ6, TwsTick::Ended { code: Some(354), message: "Requested market data is not subscribed".into() });
        until("reported", || feed.unsubscribed_reason(2).is_some()).await;
        assert_eq!(feed.unsubscribed_reason(2).as_deref(), Some("IBKR: no market data subscription"));
        // The session goes on for the other line; nothing is resubscribed.
        fake.tick(AAPL, val(TickField::Bid, 189.5));
        fake.tick(AAPL, val(TickField::Ask, 189.52));
        assert_eq!(next(&mut quotes).await.instrument_id, 1);
        assert_eq!(opened(&fake, AAPL), 1);
    }

    #[tokio::test]
    async fn released_listings_free_their_lines() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, dir) = rig((1..=n).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes) = run_held(feed.clone(), (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        // As the core does: listings are re-read for the held set before it is told.
        dir.replace((11..=n + 1).map(|id| (id, stk(1000 + id))).collect());
        md.unsubscribe("held", &(1..=10).collect::<Vec<_>>());
        md.subscribe("held", Priority::Held, vec![inst(n + 1, "S", "SPOT", "XNYS")]);
        until("the new listing has a line", || opened(&fake, 1000 + n + 1) == 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(feed.unsubscribed_reason(n + 1), None);
    }

    #[tokio::test]
    async fn at_the_cap_with_everything_still_held_a_new_listing_is_refused_without_a_rebuild() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, _) = rig((1..=n + 1).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes) = run_held(feed.clone(), (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        md.subscribe("held", Priority::Held, vec![inst(n + 1, "S", "SPOT", "XNYS")]);
        until("refused", || feed.unsubscribed_reason(n + 1).is_some()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(feed.unsubscribed_reason(n + 1).as_deref(), Some("IBKR line limit"));
        assert_eq!(fake.subscribed.lock().unwrap().len(), IBKR_MAX_LINES, "no line dropped and reopened");
    }

    /// Whether the line of `con_id` was cancelled (its stream dropped).
    fn cancelled(fake: &FakeTws, con_id: i64) -> bool {
        fake.lines.lock().unwrap().get(&con_id).is_some_and(|tx| tx.is_closed())
    }

    fn cancelled_count(fake: &FakeTws) -> usize {
        fake.lines.lock().unwrap().values().filter(|tx| tx.is_closed()).count()
    }

    /// A cap full of watchlist lines: a held listing takes the line of the
    /// worst one (highest id at equal priority), which is refused for the cap.
    #[tokio::test]
    async fn ibkr_better_priority_takes_a_line_at_the_cap() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, _) = rig((1..=n + 1).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes, _) = run_as(feed.clone(), "watchlist", Priority::Watchlist, (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        md.subscribe("held", Priority::Held, vec![inst(n + 1, "S", "SPOT", "XNYS")]);
        until("the held listing has a line", || opened(&fake, 1000 + n + 1) == 1).await;
        until("the bumped line is cancelled", || cancelled(&fake, 1000 + n)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(cancelled_count(&fake), 1, "one watchlist line gives way");
        assert_eq!(feed.unsubscribed_reason(n).as_deref(), Some("IBKR line limit"));
        assert_eq!(feed.unsubscribed_reason(n + 1), None);
    }

    /// A lower priority never takes a line from a higher one.
    #[tokio::test]
    async fn viewed_never_bumps_held() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, _) = rig((1..=n + 1).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes) = run_held(feed.clone(), (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        md.subscribe("viewed", Priority::Viewed, vec![inst(n + 1, "S", "SPOT", "XNYS")]);
        until("refused", || feed.unsubscribed_reason(n + 1).is_some()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(feed.unsubscribed_reason(n + 1).as_deref(), Some(LINE_LIMIT_REASON));
        assert_eq!(cancelled_count(&fake), 0, "no held line cancelled");
        assert_eq!(fake.subscribed.lock().unwrap().len(), IBKR_MAX_LINES);
    }

    /// A listing nobody wants any more has its line cancelled mid-session;
    /// the other lines carry on without a rebuild.
    #[tokio::test]
    async fn ibkr_cancels_removed_lines() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let (md, mut quotes) = run_held(feed, vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;
        md.unsubscribe("held", &[2]);
        until("ESZ6 cancelled", || cancelled(&fake, ESZ6)).await;
        fake.tick(AAPL, val(TickField::Bid, 189.5));
        fake.tick(AAPL, val(TickField::Ask, 189.52));
        assert_eq!(next(&mut quotes).await.instrument_id, 1);
        assert_eq!(opened(&fake, AAPL), 1, "no rebuild");
        assert!(!cancelled(&fake, AAPL));
    }

    /// A listing refused for the cap gets the line a removal frees.
    #[tokio::test]
    async fn a_capped_listing_gets_the_line_a_removal_frees() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, _) = rig((1..=n + 1).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes) = run_held(feed.clone(), (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        md.subscribe("held", Priority::Held, vec![inst(n + 1, "S", "SPOT", "XNYS")]);
        until("refused", || feed.unsubscribed_reason(n + 1).is_some()).await;
        md.unsubscribe("held", &[1]);
        until("the capped listing has a line", || opened(&fake, 1000 + n + 1) == 1).await;
        assert!(cancelled(&fake, 1001));
        until("no longer refused", || feed.unsubscribed_reason(n + 1).is_none()).await;
    }

    /// Moving up (watchlist → held) keeps the line: it is not reopened, and
    /// it is no longer the one a better listing bumps.
    #[tokio::test]
    async fn a_listing_keeps_its_line_when_its_priority_changes() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, _) = rig((1..=n + 1).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes, _) = run_as(feed.clone(), "watchlist", Priority::Watchlist, (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        md.subscribe("held", Priority::Held, vec![inst(n, "S", "SPOT", "XNYS")]);
        md.subscribe("viewed", Priority::Viewed, vec![inst(n + 1, "S", "SPOT", "XNYS")]);
        until("the viewed listing has a line", || opened(&fake, 1000 + n + 1) == 1).await;
        until("the worst watchlist line gave way", || cancelled(&fake, 1000 + n - 1)).await;
        assert!(!cancelled(&fake, 1000 + n), "the now-held line stays");
        assert_eq!(opened(&fake, 1000 + n), 1, "and is not reopened");
        assert_eq!(feed.unsubscribed_reason(n), None);
    }

    /// Swapping lines at the cap: every cancel reaches IBKR before any new
    /// line is asked for, so the swap never holds more than the cap.
    #[tokio::test]
    async fn cancels_go_out_before_new_lines_open() {
        let n = IBKR_MAX_LINES as i64;
        let (fake, feed, _) = rig((1..=n + 2).map(|id| (id, stk(1000 + id))).collect());
        let (md, _quotes) = run_held(feed.clone(), (1..=n).map(|id| inst(id, "S", "SPOT", "XNYS")).collect());
        lines_open(&fake, IBKR_MAX_LINES).await;
        md.unsubscribe("held", &[1, 2]);
        md.subscribe("held", Priority::Held, vec![inst(n + 1, "S", "SPOT", "XNYS"), inst(n + 2, "S", "SPOT", "XNYS")]);
        until("both new lines open", || opened(&fake, 1000 + n + 1) == 1 && opened(&fake, 1000 + n + 2) == 1).await;
        let calls = fake.line_calls.lock().unwrap().clone();
        let at = |call: (&'static str, i64)| calls.iter().position(|c| *c == call).unwrap_or_else(|| panic!("no {call:?} in {calls:?}"));
        let last_cancel = at(("cancel", 1001)).max(at(("cancel", 1002)));
        let first_open = at(("open", 1000 + n + 1)).min(at(("open", 1000 + n + 2)));
        assert!(last_cancel < first_open, "cancels before opens: {:?}", &calls[IBKR_MAX_LINES..]);
        assert_eq!(feed.unsubscribed_reason(n + 1), None);
    }

    /// IBKR's own ticker limit (101) is a line limit too: the listing gets a
    /// line once one frees up, without waiting for the next session.
    #[tokio::test]
    async fn an_ibkr_ticker_limit_refusal_is_retried_when_a_line_frees() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let (md, _quotes) = run_held(feed.clone(), vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;
        fake.tick(ESZ6, TwsTick::Ended { code: Some(101), message: "Max number of tickers has been reached".into() });
        until("refused", || feed.unsubscribed_reason(2).is_some()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(opened(&fake, ESZ6), 1, "not retried at once");
        md.unsubscribe("held", &[1]);
        until("ESZ6 reopened", || opened(&fake, ESZ6) == 2).await;
        until("no longer refused", || feed.unsubscribed_reason(2).is_none()).await;
        assert_eq!(opened(&fake, AAPL), 1, "no rebuild");
    }

    /// A listing that is only viewed (not held, no order) gets its conId from
    /// the wanted set and then a line.
    #[tokio::test]
    async fn viewed_ibkr_listing_gets_its_conid_and_a_line() {
        let fake = Arc::new(FakeTws::new());
        let dir = Arc::new(Listings::default());
        let client = fake.clone();
        let feed = Arc::new(IbkrQuotes::new(
            Arc::new(move || Some(client.clone() as Arc<dyn TwsClient>)),
            Arc::new(|| None),
            dir.clone(),
            Arc::new(LineBook::default()),
        ));
        let (md, _quotes, _) = run_as(feed, "held", Priority::Held, vec![]);
        let read = |ids: Vec<i64>| async move { Ok::<_, String>(ids.into_iter().filter(|id| *id == 7).map(|id| (id, stk(AAPL))).collect()) };
        tokio::spawn(follow_listings(md.clone(), dir.clone(), read));
        md.subscribe("view:1", Priority::Viewed, vec![inst(7, "AAPL", "SPOT", "XNAS")]);
        until("conId known", || dir.get(7) == Lookup::Known(stk(AAPL))).await;
        until("a line", || opened(&fake, AAPL) == 1).await;
        // Nobody views it any more: its listing and line go.
        md.unsubscribe_owner("view:1");
        until("line cancelled", || cancelled(&fake, AAPL)).await;
    }

    #[tokio::test]
    async fn any_coded_line_error_refuses_only_that_line() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let mut quotes = run_on_gateway(feed.clone(), vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;
        fake.tick(ESZ6, TwsTick::Ended { code: Some(101), message: "Max number of tickers has been reached".into() });
        until("reported", || feed.unsubscribed_reason(2).is_some()).await;
        assert!(feed.unsubscribed_reason(2).unwrap().contains("101"));
        fake.tick(AAPL, val(TickField::Bid, 189.5));
        fake.tick(AAPL, val(TickField::Ask, 189.52));
        assert_eq!(next(&mut quotes).await.instrument_id, 1, "the other lines keep streaming");
        assert_eq!(opened(&fake, AAPL), 1, "no resubscribe");
    }

    #[tokio::test]
    async fn a_gateway_that_lost_ibkr_is_not_reported_live() {
        use crate::stream_health::StreamState;
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let (_md, _quotes, health) = run_watched(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        until("live", || health.snapshot()[0].state == StreamState::Live).await;
        let _ = fake.events_tx.send(TwsEvent::Error { order_id: None, code: 1100, message: "Connectivity between IB and TWS has been lost".into() });
        until("not live", || health.snapshot()[0].state != StreamState::Live).await;
        assert_eq!(health.snapshot()[0].last_error.as_deref(), Some("IB Gateway lost its connection to IBKR"));
        let _ = fake.events_tx.send(TwsEvent::Error { order_id: None, code: 1102, message: "restored, data maintained".into() });
        until("live again", || health.snapshot()[0].state == StreamState::Live).await;
        assert_eq!(opened(&fake, AAPL), 1, "1102 keeps the lines");
    }

    /// 2103: the API socket is up but a market data farm is not: lines are
    /// silent, so the stream is not live (no quiet book, the router fails
    /// over). 2104/2106 for that farm: live again, as a new session.
    #[tokio::test]
    async fn a_broken_market_data_farm_is_not_live_until_it_is_ok_again() {
        use crate::stream_health::StreamState;
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let (_md, _quotes, health) = run_watched(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        until("live", || health.snapshot()[0].state == StreamState::Live).await;
        let before = health.snapshot()[0].connected_since.unwrap();
        let farm = |code: i32, text: &str| TwsEvent::Error { order_id: None, code, message: text.into() };
        let _ = fake.events_tx.send(farm(2103, "Market data farm connection is broken:usfarm"));
        let _ = fake.events_tx.send(farm(2103, "Market data farm connection is broken:eufarm"));
        until("not live", || health.snapshot()[0].state != StreamState::Live).await;
        assert_eq!(health.snapshot()[0].last_error.as_deref(), Some(FARM_BROKEN));
        assert!(!health.feed_live_since("IBKR_TWS", before, chrono::Utc::now()), "a quiet book is not assumed");
        // one farm back is not all of them
        let _ = fake.events_tx.send(farm(2104, "Market data farm connection is OK:usfarm"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(health.snapshot()[0].state != StreamState::Live);
        let _ = fake.events_tx.send(farm(2106, "HMDS data farm connection is OK:ushmds"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(health.snapshot()[0].state != StreamState::Live, "another farm's OK does not clear eufarm");
        let _ = fake.events_tx.send(farm(2104, "Market data farm connection is OK:eufarm"));
        until("live again", || health.snapshot()[0].state == StreamState::Live).await;
        let after = health.snapshot()[0].connected_since.unwrap();
        assert!(after > before, "a new session: marks from before the outage are no quiet book");
        assert_eq!(opened(&fake, AAPL), 1, "the lines carry on");
    }

    /// A session restart on the same connection (a line ended, 1101, a
    /// line-limit rebuild) keeps the broken farms: no live during the outage.
    /// 2108 (farm inactive, available on demand) counts as OK.
    #[tokio::test]
    async fn a_broken_farm_survives_a_session_restart_on_the_same_connection() {
        use crate::stream_health::StreamState;
        let (fake, feed, _) = rig(vec![(1, stk(AAPL))]);
        let (_md, _quotes, health) = run_watched(feed, vec![inst(1, "AAPL", "SPOT", "XNAS")]);
        lines_open(&fake, 1).await;
        until("live", || health.snapshot()[0].state == StreamState::Live).await;
        let farm = |code: i32, text: &str| TwsEvent::Error { order_id: None, code, message: text.into() };
        let _ = fake.events_tx.send(farm(2103, "Market data farm connection is broken:usfarm"));
        until("not live", || health.snapshot()[0].state != StreamState::Live).await;
        fake.lines.lock().unwrap().remove(&AAPL); // the line ends: the session restarts
        until("resubscribed", || opened(&fake, AAPL) == 2).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(health.snapshot()[0].state != StreamState::Live, "still broken after the restart");
        let _ = fake.events_tx.send(farm(2108, "Market data farm connection is inactive but should be available upon demand.usfarm"));
        until("live again", || health.snapshot()[0].state == StreamState::Live).await;
    }

    #[test]
    fn farm_names_keep_their_dots() {
        assert_eq!(farm_of("Market data farm connection is broken:usfarm.nj"), "usfarm.nj");
        assert_eq!(farm_of("Market data farm connection is OK:usfarm.nj"), "usfarm.nj");
        assert_eq!(
            farm_of("Market data farm connection is inactive but should be available upon demand.usfarm.nj"),
            "usfarm.nj"
        );
        assert_eq!(farm_of("Market data farm connection is broken:usopt"), "usopt");
    }

    #[test]
    fn stopping_the_feed_clears_the_process_wide_refusals() {
        let id = 987_654_321;
        lines().refuse(id, None, LINE_LIMIT_REASON);
        assert_eq!(unsubscribed_reason(id).as_deref(), Some(LINE_LIMIT_REASON));
        let feed = crate::connectors::Connector::connection_feed(&crate::connectors::ibkr_tws::IbkrTws).expect("IBKR serves a connection feed");
        (feed.stopped)();
        assert_eq!(unsubscribed_reason(id), None);
    }

    #[test]
    fn a_cleared_side_or_a_crossed_book_is_not_two_sided() {
        let mut l = Line::default();
        l.apply(val(TickField::Bid, 10.0));
        l.apply(val(TickField::Ask, 10.2));
        assert_eq!(l.quote(1).map(|q| (q.bid, q.ask)), Some((10.0, 10.2)));
        // IBKR's -1: no bid now. The old bid must not linger.
        assert!(l.apply(TwsTick::Cleared { field: TickField::Bid }));
        assert!(l.quote(1).is_none(), "one side and no trade: no quote");
        l.apply(val(TickField::Last, 10.1));
        assert_eq!(l.quote(1).map(|q| (q.bid, q.ask, q.last)), Some((0.0, 0.0, Some(10.1))));
        // Crossed: bid above ask is no book; the last trade still prices it.
        l.apply(val(TickField::Bid, 10.5));
        assert_eq!(l.quote(1).map(|q| (q.bid, q.ask, q.last)), Some((0.0, 0.0, Some(10.1))));
        l.apply(val(TickField::Bid, 10.2));
        assert_eq!(l.quote(1).map(|q| (q.bid, q.ask)), Some((10.2, 10.2)), "a locked book is two-sided");
    }

    #[tokio::test]
    async fn a_no_bar_answer_is_remembered_for_the_session() {
        let (fake, _, dir) = rig(vec![(5, IbkrListing { con_id: 700001, sec_type: SecType::Opt, exchange: "SMART".into() })]);
        let src = closes(&fake, dir);
        let opt = inst(5, "AAPL  261218C00200000", "OPTION", "XNAS");
        assert_eq!(src.close(&opt, day(23)).await.unwrap(), None, "no trade that day: no bar");
        assert_eq!(src.close(&opt, day(23)).await.unwrap(), None);
        assert_eq!(fake.history_requests.load(std::sync::atomic::Ordering::SeqCst), 1, "asked IBKR once");
        fake.daily_bars.lock().unwrap().insert(700001, vec![(day(24), 3.1)]);
        assert_eq!(src.close(&opt, day(24)).await.unwrap(), Some((3.1, CloseKind::OfficialClose)), "another session is asked");
    }

    #[tokio::test]
    async fn ibkr_streams_quotes_for_held_listings() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let held = vec![
            inst(1, "AAPL", "SPOT", "XNAS"),
            inst(2, "ESZ6", "FUTURE", "XCME"),
            inst(3, "BTCUSDT", "SPOT", "BINANCE"),
            inst(4, "MSFT", "SPOT", "XNAS"), // no IBKR listing (conId) known
        ];
        let mut quotes = run_on_gateway(feed, held);
        lines_open(&fake, 2).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut opened = fake.subscribed.lock().unwrap().clone();
        opened.sort();
        assert_eq!(opened, vec![AAPL, ESZ6], "only held listings with an IBKR conId get a line");

        fake.tick(ESZ6, val(TickField::Bid, 5010.25));
        fake.tick(ESZ6, val(TickField::Ask, 5010.5));
        let q = next(&mut quotes).await;
        assert_eq!((q.instrument_id, q.bid, q.ask, q.last, q.delayed), (2, 5010.25, 5010.5, None, false));
        assert_eq!(q.source_code, SOURCE_CODE);
        assert_eq!(SOURCE_CODE, "IBKR_TWS", "the mark router ranks by this product code");
    }

    #[tokio::test]
    async fn separate_last_and_bid_ask_ticks_merge_into_one_quote() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;

        fake.tick(AAPL, val(TickField::Bid, 189.5));
        fake.tick(AAPL, val(TickField::BidSize, 300.0));
        fake.tick(AAPL, val(TickField::Ask, 189.52));
        let q = next(&mut quotes).await;
        assert_eq!((q.bid, q.ask, q.last), (189.5, 189.52, None), "one side alone is no quote");
        assert_eq!(q.bid_size, 300);
        fake.tick(AAPL, val(TickField::Last, 189.51));
        let q = next(&mut quotes).await;
        assert_eq!((q.bid, q.ask, q.last), (189.5, 189.52, Some(189.51)), "a last tick keeps the book");
        assert_eq!(q.bid_size, 300);

        // A line that has only traded: a last-only quote (no book to keep).
        fake.tick(ESZ6, val(TickField::Last, 5011.0));
        let q = next(&mut quotes).await;
        assert_eq!((q.instrument_id, q.bid, q.ask, q.last), (2, 0.0, 0.0, Some(5011.0)));
    }

    #[tokio::test]
    async fn delayed_ticks_mark_the_quote_delayed() {
        let (fake, feed, _) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        let mut quotes = run_on_gateway(feed, vec![inst(1, "AAPL", "SPOT", "XNAS"), inst(2, "ESZ6", "FUTURE", "XCME")]);
        lines_open(&fake, 2).await;

        // AAPL: IBKR says the line is delayed (type 3), and sends delayed tick types.
        fake.tick(AAPL, TwsTick::DataType { delayed: true });
        fake.tick(AAPL, TwsTick::Value { field: TickField::Bid, value: 189.5, delayed: true });
        fake.tick(AAPL, TwsTick::Value { field: TickField::Ask, value: 189.52, delayed: true });
        let q = next(&mut quotes).await;
        assert!(q.delayed && q.instrument_id == 1);

        // ESZ6: live ticks.
        fake.tick(ESZ6, val(TickField::Bid, 5010.25));
        fake.tick(ESZ6, val(TickField::Ask, 5010.5));
        let q = next(&mut quotes).await;
        assert!(!q.delayed && q.instrument_id == 2);
    }

    #[tokio::test]
    async fn beyond_the_line_limit_is_reported() {
        let n = IBKR_MAX_LINES as i64 + 2;
        let (fake, feed, _) = rig((1..=n).map(|id| (id, stk(1000 + id))).collect());
        let held = (1..=n).map(|id| inst(id, &format!("S{id}"), "SPOT", "XNYS")).collect();
        let _quotes = run_on_gateway(feed.clone(), held);
        lines_open(&fake, IBKR_MAX_LINES).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(fake.subscribed.lock().unwrap().len(), IBKR_MAX_LINES, "no line beyond the cap");
        assert_eq!(feed.unsubscribed_reason(n).as_deref(), Some("IBKR line limit"));
        assert_eq!(feed.unsubscribed_reason(n - 1).as_deref(), Some("IBKR line limit"));
        assert_eq!(feed.unsubscribed_reason(1), None, "the first listings by id have lines");
        assert_eq!(IBKR_MAX_LINES, 90);
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
    }

    fn closes(fake: &Arc<FakeTws>, dir: Arc<Listings>) -> IbkrCloses {
        let client = fake.clone();
        IbkrCloses::new(Arc::new(move || Some(client.clone() as Arc<dyn TwsClient>)), dir)
    }

    #[tokio::test]
    async fn futures_close_is_settlement() {
        let (fake, _, dir) = rig(vec![(1, stk(AAPL)), (2, fut(ESZ6))]);
        fake.daily_bars.lock().unwrap().insert(ESZ6, vec![(day(20), 5001.0), (day(23), 5010.5)]);
        fake.daily_bars.lock().unwrap().insert(AAPL, vec![(day(23), 189.98)]);
        let src = closes(&fake, dir);
        assert_eq!(src.product(), "IBKR_TWS");

        let es = inst(2, "ESZ6", "FUTURE", "XCME");
        assert_eq!(src.close(&es, day(23)).await.unwrap(), Some((5010.5, CloseKind::Settlement)));
        assert_eq!(src.close(&inst(1, "AAPL", "SPOT", "XNAS"), day(23)).await.unwrap(), Some((189.98, CloseKind::OfficialClose)));
        // No bar dated the 22nd (a Sunday): no close, never Friday's.
        assert_eq!(src.close(&es, day(22)).await.unwrap(), None);
        // Not an IBKR listing: not this source's to answer.
        assert_eq!(src.close(&inst(9, "MSFT", "SPOT", "XNAS"), day(23)).await.unwrap(), None);
        assert_eq!(src.close(&inst(3, "BTCUSDT", "SPOT", "BINANCE"), day(23)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_close_before_the_listings_are_known_is_retried() {
        let fake = Arc::new(FakeTws::new());
        let src = closes(&fake, Arc::new(Listings::default()));
        assert!(src.close(&inst(1, "AAPL", "SPOT", "XNAS"), day(23)).await.is_err(), "not loaded yet: an error, so it is retried");
    }

    #[tokio::test]
    async fn pacing_limits_history_requests() {
        let n = HISTORY_MAX_REQUESTS as i64 + 1;
        let (fake, _, dir) = rig((1..=n).map(|id| (id, stk(1000 + id))).collect());
        let src = closes(&fake, dir);
        for id in 1..n {
            src.close(&inst(id, "S", "SPOT", "XNYS"), day(23)).await.unwrap();
        }
        let err = src.close(&inst(n, "S", "SPOT", "XNYS"), day(23)).await.unwrap_err();
        assert!(err.contains("pacing"), "{err}");
        assert_eq!(fake.history_requests.load(std::sync::atomic::Ordering::SeqCst), HISTORY_MAX_REQUESTS);
        assert_eq!(HISTORY_MAX_REQUESTS, 60);

        // An identical request inside 15 s is refused too, before IBKR sees it.
        let mut p = Pacer::default();
        let t0 = std::time::Instant::now();
        assert!(p.admit(close_key(1, day(23)), t0).is_ok());
        assert!(p.admit(close_key(1, day(23)), t0 + Duration::from_secs(5)).is_err());
        assert!(p.admit(close_key(2, day(23)), t0 + Duration::from_secs(5)).is_ok(), "another contract may go");
        assert!(p.admit(close_key(1, day(23)), t0 + Duration::from_secs(16)).is_ok());
        // The window slides: after 10 minutes the oldest requests no longer count.
        let mut p = Pacer::default();
        for i in 0..HISTORY_MAX_REQUESTS as i64 {
            p.admit(close_key(i, day(23)), t0).unwrap();
        }
        assert!(p.admit(close_key(999, day(23)), t0 + Duration::from_secs(60)).is_err());
        assert!(p.admit(close_key(999, day(23)), t0 + Duration::from_secs(601)).is_ok());
    }

    fn bars_on(fake: &Arc<FakeTws>, dir: Arc<Listings>, pacer: SharedPacer) -> IbkrBars {
        let client = fake.clone();
        IbkrBars::new(Arc::new(move || Some(client.clone() as Arc<dyn TwsClient>)), dir, pacer)
    }

    fn utc(y: i32, m: u32, d: u32, h: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, y, m, d, h, 0, 0).unwrap()
    }

    fn tws_bar(time: chrono::DateTime<chrono::Utc>, px: f64) -> crate::connectors::ibkr_tws::client::TwsBar {
        crate::connectors::ibkr_tws::client::TwsBar { time, open: px, high: px + 1.0, low: px - 1.0, close: px + 0.5, volume: Some(10.0) }
    }

    #[tokio::test]
    async fn ibkr_bar_requests_split_by_max_duration() {
        use crate::md::bars::{BarOrigin, BarSource, BarTier};
        let (fake, _, dir) = rig(vec![(1, stk(AAPL))]);
        let a = inst(1, "AAPL", "SPOT", "XNAS");
        let src = bars_on(&fake, dir, SharedPacer::default());
        assert_eq!(src.product(), "IBKR_TWS");
        let requests = || fake.history_requests.load(std::sync::atomic::Ordering::SeqCst);

        // 1m: at most a day per request, so three days is three requests; the
        // bars come back oldest first, inside [from, to), once each.
        let from = utc(2026, 11, 20, 0);
        fake.bars.lock().unwrap().insert(AAPL, (0..72).map(|h| tws_bar(from + chrono::Duration::hours(h), 100.0 + h as f64)).chain([tws_bar(utc(2026, 11, 23, 0), 1.0), tws_bar(utc(2026, 11, 19, 23), 1.0)]).collect());
        let got = src.bars(&a, BarTier::M1, from, from + chrono::Duration::days(3)).await.unwrap();
        assert_eq!(requests(), 3);
        assert_eq!(got.len(), 72);
        assert!(got.windows(2).all(|w| w[0].open_time < w[1].open_time));
        assert!(got.iter().all(|b| b.origin == BarOrigin::Venue && b.product == "IBKR_TWS"));
        assert_eq!((got[0].open, got[0].volume), (100.0, Some(10.0)));

        // Asked newest first.
        let ends: Vec<_> = fake.bar_requests.lock().unwrap().iter().map(|r| r.3).collect();
        assert_eq!(ends, [from + chrono::Duration::days(3), from + chrono::Duration::days(2), from + chrono::Duration::days(1)]);

        // 1h: up to a month per request; 45 days is two (bars in both).
        fake.bars.lock().unwrap().insert(AAPL, (0..45).map(|d| tws_bar(from + chrono::Duration::days(d) + chrono::Duration::hours(15), 1.0)).collect());
        fake.history_requests.store(0, std::sync::atomic::Ordering::SeqCst);
        src.bars(&a, BarTier::H1, from, from + chrono::Duration::days(45)).await.unwrap();
        assert_eq!(requests(), 2);

        // 1D: one request for any span (IBKR takes years). Daily bars are dated at 00:00 UTC.
        fake.history_requests.store(0, std::sync::atomic::Ordering::SeqCst);
        src.bars(&a, BarTier::D1, from - chrono::Duration::days(3000), from + chrono::Duration::days(400)).await.unwrap();
        assert_eq!(requests(), 1);

        // Not an IBKR listing: nothing, and IBKR is not asked.
        fake.history_requests.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(src.bars(&inst(9, "MSFT", "SPOT", "XNAS"), BarTier::D1, from, from + chrono::Duration::days(3)).await.unwrap().is_empty());
        assert_eq!(requests(), 0);
    }

    /// A short pacing wait is waited out; a long one does not hold the
    /// request: it stops with what it has and nothing covered.
    #[tokio::test(start_paused = true)]
    async fn ibkr_history_waits_briefly_for_pacing() {
        use crate::md::bars::{BarSource, BarTier};
        let (fake, _, dir) = rig(vec![(1, stk(AAPL))]);
        let pacer = SharedPacer::default();
        let src = Arc::new(bars_on(&fake, dir, pacer.clone()));
        let a = inst(1, "AAPL", "SPOT", "XNAS");
        let from = utc(2026, 11, 20, 0);
        // The window is full (closes and bars share it) for 10 minutes: no wait, an error.
        let now = tokio::time::Instant::now().into_std();
        for i in 0..HISTORY_MAX_REQUESTS as i64 {
            pacer.lock().unwrap().admit(close_key(5000 + i, day(23)), now).unwrap();
        }
        let started = tokio::time::Instant::now();
        let err = src.bars(&a, BarTier::D1, from, from + chrono::Duration::days(3)).await.unwrap_err();
        assert!(err.message.contains("pacing"), "{}", err.message);
        assert_eq!((err.partial.len(), err.covered), (0, None));
        assert!(started.elapsed() < Duration::from_secs(1), "a long wait is not waited");
        assert_eq!(fake.history_requests.load(std::sync::atomic::Ordering::SeqCst), 0);

        // An identical request 12 s ago: the 3 s left are waited out.
        let pacer = SharedPacer::default();
        let src = Arc::new(bars_on(&fake, rig(vec![(1, stk(AAPL))]).2, pacer.clone()));
        let to = from + chrono::Duration::days(3);
        pacer.lock().unwrap().admit_bar((AAPL, 3, from.timestamp(), to.timestamp()), tokio::time::Instant::now().into_std()).unwrap();
        tokio::time::advance(Duration::from_secs(12)).await;
        let task = tokio::spawn({
            let (src, a) = (src.clone(), a.clone());
            async move { src.bars(&a, BarTier::D1, from, to).await }
        });
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "inside the short wait it waits");
        tokio::time::advance(Duration::from_secs(3)).await;
        task.await.unwrap().unwrap();
        assert_eq!(fake.history_requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A failing older chunk keeps the newer bars, complete from the failed
    /// chunk's end; IBKR's "no data" is an empty answer, and a run of them
    /// ends the history (the rest counts as answered).
    #[tokio::test]
    async fn ibkr_history_keeps_newer_bars_and_ends_on_no_data() {
        use crate::md::bars::{BarSource, BarTier};
        let (fake, _, dir) = rig(vec![(1, stk(AAPL))]);
        let src = bars_on(&fake, dir, SharedPacer::default());
        let a = inst(1, "AAPL", "SPOT", "XNAS");
        let day0 = utc(2026, 11, 10, 0);
        let d = |n| day0 + chrono::Duration::days(n);
        fake.bars.lock().unwrap().insert(AAPL, (0..10).map(|n| tws_bar(d(n) + chrono::Duration::hours(15), n as f64)).collect());
        // The chunk ending day 7 fails: days 7..10 are kept and complete.
        fake.bar_errors.lock().unwrap().insert((AAPL, d(7)), (504, "Not connected".into()));
        let err = src.bars(&a, BarTier::M1, d(0), d(10)).await.unwrap_err();
        assert_eq!(err.partial.iter().map(|b| b.open_time).collect::<Vec<_>>(), [d(7), d(8), d(9)].map(|t| t + chrono::Duration::hours(15)));
        assert_eq!(err.covered, Some((d(7), d(10))));

        // "No data" for four days in a row (days 3..7): older days are not asked, and the whole range is answered.
        let no_data = (162, "Historical Market Data Service error message:HMDS query returned no data: AAPL@SMART Trades".to_string());
        let mut errors = fake.bar_errors.lock().unwrap();
        errors.clear();
        for n in 4..=7 {
            errors.insert((AAPL, d(n)), no_data.clone());
        }
        drop(errors);
        fake.bar_requests.lock().unwrap().clear();
        // (a fresh pacer: these are the same requests again within 15 s)
        let src = bars_on(&fake, rig(vec![(1, stk(AAPL))]).2, SharedPacer::default());
        let got = src.bars(&a, BarTier::M1, d(0), d(10)).await.unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(fake.bar_requests.lock().unwrap().last().map(|r| r.2), Some(d(3)), "stopped after the fourth empty day");

        // A pacing violation (also 162) is a failure, not an empty answer.
        fake.bar_errors.lock().unwrap().insert((AAPL, d(10)), (162, "Historical data request pacing violation".into()));
        let src = bars_on(&fake, rig(vec![(1, stk(AAPL))]).2, SharedPacer::default());
        let err = src.bars(&a, BarTier::M1, d(9), d(10)).await.unwrap_err();
        assert!(err.message.contains("pacing violation"), "{}", err.message);
    }

    /// A listing the last refresh did not have (just opened in Trade) is read
    /// on demand, not answered as "no IBKR contract".
    #[tokio::test]
    async fn ibkr_history_reads_an_unloaded_listing_on_demand() {
        use crate::md::bars::{BarSource, BarTier};
        let (fake, _, dir) = rig(vec![]);
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();
        dir.set_reader(Arc::new(move |ids: Vec<i64>| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(ids.into_iter().filter(|id| *id == 1).map(|id| (id, stk(AAPL))).collect()) })
        }));
        let from = utc(2026, 11, 20, 0);
        fake.bars.lock().unwrap().insert(AAPL, vec![tws_bar(from, 1.0)]);
        let src = bars_on(&fake, dir.clone(), SharedPacer::default());
        let got = src.bars(&inst(1, "AAPL", "SPOT", "XNAS"), BarTier::D1, from, from + chrono::Duration::days(1)).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Truly no contract: empty, still not an error.
        assert!(src.bars(&inst(2, "MSFT", "SPOT", "XNAS"), BarTier::D1, from, from + chrono::Duration::days(1)).await.unwrap().is_empty());
        // The close source reads it the same way.
        fake.daily_bars.lock().unwrap().insert(AAPL, vec![(day(23), 189.98)]);
        let closes = IbkrCloses::with_pacer(
            {
                let c = fake.clone();
                Arc::new(move || Some(c.clone() as Arc<dyn TwsClient>))
            },
            dir,
            SharedPacer::default(),
        );
        assert_eq!(closes.close(&inst(1, "AAPL", "SPOT", "XNAS"), day(23)).await.unwrap(), Some((189.98, CloseKind::OfficialClose)));
    }

    #[test]
    fn bars_leave_room_for_closes() {
        let mut p = Pacer::default();
        let t0 = std::time::Instant::now();
        for i in 0..HISTORY_BAR_REQUESTS as i64 {
            p.admit_bar((i, 1, 0, 23), t0).unwrap();
        }
        assert_eq!(HISTORY_BAR_REQUESTS, 50);
        assert!(p.admit(close_key(900, day(23)), t0).is_ok(), "a close still gets a slot at once");
        assert!(p.admit_bar((901, 1, 0, 23), t0).is_err(), "the 51st bar request waits");
        assert!(p.admit_bar((901, 1, 0, 23), t0 + Duration::from_secs(601)).is_ok());
    }

    #[tokio::test]
    async fn ibkr_hourly_bars_align_to_utc() {
        use crate::md::bars::{BarSource, BarTier};
        let (fake, _, dir) = rig(vec![(1, stk(AAPL))]);
        let src = bars_on(&fake, dir, SharedPacer::default());
        // IBKR's regular session opens at 14:30Z: half-hour bars from there.
        let half = |t, o: f64, h, l, c, v| crate::connectors::ibkr_tws::client::TwsBar { time: t, open: o, high: h, low: l, close: c, volume: Some(v) };
        fake.bars.lock().unwrap().insert(
            AAPL,
            vec![half(utc_m(14, 30), 10.0, 12.0, 9.0, 11.0, 100.0), half(utc_m(15, 0), 11.0, 15.0, 10.0, 14.0, 50.0), half(utc_m(15, 30), 14.0, 16.0, 8.0, 9.0, 25.0)],
        );
        let got = src.bars(&inst(1, "AAPL", "SPOT", "XNAS"), BarTier::H1, utc(2026, 11, 23, 0), utc(2026, 11, 24, 0)).await.unwrap();
        assert_eq!(got.iter().map(|b| b.open_time).collect::<Vec<_>>(), [utc(2026, 11, 23, 14), utc(2026, 11, 23, 15)]);
        assert_eq!((got[0].open, got[0].high, got[0].low, got[0].close, got[0].volume), (10.0, 12.0, 9.0, 11.0, Some(100.0)));
        assert_eq!((got[1].open, got[1].high, got[1].low, got[1].close, got[1].volume), (11.0, 16.0, 8.0, 9.0, Some(75.0)));
        assert!(got.iter().all(|b| b.origin == crate::md::bars::BarOrigin::Venue && b.product == "IBKR_TWS"));
    }

    fn utc_m(h: u32, m: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 11, 23, h, m, 0).unwrap()
    }

    #[test]
    fn listings_come_from_broker_instrument_rows() {
        assert_eq!(IbkrListing::from_row("265598", Some("SPOT"), Some("NASDAQ")), Some(stk(AAPL)));
        assert_eq!(IbkrListing::from_row("495512563", Some("FUTURE"), Some("CME")), Some(fut(ESZ6)));
        assert_eq!(
            IbkrListing::from_row("700001", Some("OPTION"), Some("SMART")),
            Some(IbkrListing { con_id: 700001, sec_type: SecType::Opt, exchange: "SMART".into() })
        );
        assert_eq!(IbkrListing::from_row("x", Some("SPOT"), None), None, "a conId is a number");
        assert_eq!(IbkrListing::from_row("1", Some("FUTURE"), None), None, "a future needs its exchange");
    }
}
