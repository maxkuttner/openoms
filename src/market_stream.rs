//! Live market data for one listing over a WebSocket (`GET /market/stream`):
//! the chart's live candle, the order book and the trades tape.
//!
//! Unlike `/updates` this socket carries data, not notices: market data holds
//! no account information, so any signed-in principal may watch any listing
//! (same upgrade and credential checks as `/updates`).
//!
//! A socket keeps its listing priced (owner `view:<id>` at
//! [`Priority::Viewed`]) and its principal's watchlist (owner
//! `watch:<principal>` at [`Priority::Watchlist`]); both are shared across
//! sockets and let go [`VIEW_GRACE`] after the last one closes (a reload
//! reconnects well within it). Every frame is throttled per socket and
//! nothing is buffered without bound: a slow socket lags its own receivers
//! and skips ahead.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use dataprovider::{BookSnapshot, InstrumentRef, MarketEvent, Priority, Side, Trade};
use futures_util::{SinkExt, StreamExt};
use gateway::md::bars::Bar;
use gateway::md::live::Watch;
use gateway::md::plans::Level;
use gateway::md::products::products;
use gateway::md::MdHandle;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{sleep_until, Duration, Instant};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::data_plans::Evidence;
use crate::event_bus::AuthChanged;
use crate::marks::MarkStore;
use crate::live_updates::{socket_credential, upgrade_allowed, AUTH_REVOKED_REASON, HEARTBEAT_SECS};
use crate::venue_sources::VenuePolicy;

/// How long a listing (or a watchlist) stays subscribed after its last socket closes.
pub const VIEW_GRACE: Duration = Duration::from_secs(30);
/// At most one book frame this often (latest wins).
const BOOK_EVERY: Duration = Duration::from_millis(500);
/// Trades go out in batches this far apart.
const TRADES_EVERY: Duration = Duration::from_millis(250);
/// At most one live candle update this often.
const BAR_EVERY: Duration = Duration::from_secs(1);
/// Book levels per side sent.
const BOOK_LEVELS: usize = 20;
/// Trades kept per batch: the tape shows the last 50, older ones in a burst are dropped.
const MAX_TRADES: usize = 50;
/// How often a socket sends changed chain quotes.
const QUOTES_EVERY: Duration = Duration::from_secs(1);

/// Most instruments one socket can watch for chain quotes.
const MAX_WATCH: usize = 50;

/// Events taken at once after a wake-up, at most.
const BURST: usize = 256;
/// A better-ranked source silent this long lets the next one through.
const STALE: Duration = Duration::from_secs(5);
/// A listing's previous close is backfilled at most this often, however many
/// sockets open on it (reloads, tabs, reconnect loops).
const BACKFILL_COOLDOWN: Duration = Duration::from_secs(600);
/// Honest label when the venue has no usable data product.
pub const NO_SOURCE_NOTE: &str = "No market data for this listing: set up a source";

/// One of the venue's products, as the status frame lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProductStatus {
    pub code: String,
    pub label: String,
    /// Data feeds rank (lower is preferred).
    pub rank: usize,
    /// Stored bar tiers it serves history for (`1m`, `1h`, `1d`); empty = none.
    pub bars: Vec<&'static str>,
    /// Whether it streams individual trades.
    pub trades: bool,
    /// Book levels per side: 1 = top of book only, 0 = none.
    pub depth: u8,
    /// The data plan says this product's data for the venue is delayed.
    pub delayed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TradeItem {
    pub p: f64,
    pub s: f64,
    /// Aggressor: `buy`, `sell`, or null when the venue does not say.
    pub side: Option<&'static str>,
    /// Unix milliseconds.
    pub t: i64,
}

/// The listing's venue session as local clock times, for the chart's VWAP reset.
/// `close` before `open` means the session crosses midnight (CME: 17:00 to 16:00).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Session {
    /// IANA time zone of `open` and `close`.
    pub tz: String,
    /// `HH:MM`.
    pub open: String,
    /// `HH:MM`.
    pub close: String,
}

impl Session {
    /// None for a venue open 24/7, without a calendar or with a broken one.
    pub fn of(cal: Option<&crate::venue_calendar::VenueCalendar>) -> Option<Session> {
        let cal = cal.filter(|c| !c.closed && !c.is_24_7())?;
        Some(Session { tz: cal.tz.name().to_string(), open: cal.open?.format("%H:%M").to_string(), close: cal.close?.format("%H:%M").to_string() })
    }
}

/// What the socket sends, one JSON text frame each.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    Status { products: Vec<ProductStatus>, note: Option<String>, session: Option<Session> },
    /// `[price, size]` levels, best first; `ts` in Unix milliseconds.
    Book { bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)>, top_only: bool, delayed: bool, ts: i64 },
    Trades { items: Vec<TradeItem> },
    /// The live 1m candle; `t` is its open time in Unix seconds (as `/market/bars`).
    Bar { t: i64, o: f64, h: f64, l: f64, c: f64, v: Option<f64>, origin: &'static str, product: String },
    /// Chain quotes: only the watched ids whose bid, ask or last changed; at
    /// most once a second ([`ChainQuotes`]).
    Quotes { items: Vec<QuoteItem> },
    Heartbeat,
    /// Never sent as a text frame: the socket closes with [`AUTH_REVOKED_REASON`].
    AuthRevoked,
}

/// One watched instrument's latest prices. A side the source has no price for
/// (a last-only mark) is null. `delayed` is the mark's own delayed flag.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuoteItem {
    pub id: i64,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub last: Option<f64>,
    pub delayed: bool,
    /// Why the source has no line for it, if it refused one.
    pub refused: Option<Refused>,
    /// An option's implied volatility and greeks, from the model. Absent when the
    /// option or its underlying has no price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelQuote>,
}

/// Black-Scholes values of one option at its current price ("model": US equity options are American).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ModelQuote {
    pub iv: f64,
    pub delta: f64,
    pub gamma: f64,
    /// Per calendar day.
    pub theta: f64,
    /// Per volatility point.
    pub vega: f64,
    /// The option price the IV was solved from: `mid`, else `last`.
    pub from: &'static str,
}

/// What an option needs for the model besides its price.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Terms {
    pub kind: risk::options::OptionKind,
    pub strike: f64,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub underlying_id: i64,
    /// The underlying's continuous dividend yield.
    pub div: f64,
}

/// The model values of an option priced at `mark`, its underlying at `spot`, at `now`.
pub fn model_quote(terms: &Terms, mark: &crate::marks::Mark, spot: f64, rate: f64, now: chrono::DateTime<chrono::Utc>) -> Option<ModelQuote> {
    let (price, from) = if mark.is_two_sided() { (mark.mid(), "mid") } else { (mark.last?, "last") };
    let years = (terms.expires_at - now).num_seconds() as f64 / (365.0 * 86_400.0);
    let input = risk::options::ModelInput { kind: terms.kind, spot, strike: terms.strike, years, vol: 0.0, rate, div: terms.div };
    let iv = risk::options::implied_vol(&input, price)?;
    let g = risk::options::greeks(&risk::options::ModelInput { vol: iv, ..input });
    Some(ModelQuote { iv, delta: g.delta, gamma: g.gamma, theta: g.theta, vega: g.vega, from })
}

/// The underlying's price for the model: its mid when two-sided, else its last.
pub(crate) fn spot_of(mark: &crate::marks::Mark) -> Option<f64> {
    if mark.is_two_sided() { Some(mark.mid()) } else { mark.last }
}

/// A source's refusal of a line: its error code (none when we refused it
/// ourselves, e.g. a line limit) and the message to show.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Refused {
    pub code: Option<i32>,
    pub message: String,
}

/// Finds the refusal of an instrument's line, if any.
pub type RefusalLookup = fn(i64) -> Option<Refused>;

/// IBKR is the only source that reports refusals today.
fn ibkr_refusal(id: i64) -> Option<Refused> {
    gateway::connectors::ibkr_tws::feed::line_refusal(id).map(|r| Refused { code: r.code, message: r.message })
}

/// What a client may send.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    /// Replace the set of instruments whose quotes this socket wants.
    Watch { instrument_ids: Vec<i64> },
}

/// The venue's ranked, enabled products in Data feeds order, with their
/// capabilities and whether the data plan makes them delayed. A product the
/// data plan rules out (no data, another market) is left out, so its events
/// never reach the socket either ([`Sources`] is built from this list).
pub fn venue_products(venue: Option<&str>, policy: &VenuePolicy, entitlements: &HashMap<(String, String), Evidence>) -> Vec<ProductStatus> {
    let Some(venue) = venue else { return Vec::new() };
    let catalog = products();
    policy
        .order(venue)
        .into_iter()
        .filter_map(|(code, _)| {
            let rank = policy.rank(venue, &code)?;
            let p = catalog.iter().find(|p| p.code == code)?;
            let level = entitlements.get(&(code.clone(), venue.to_string())).map(|e| e.level);
            // as bar history: a product known to carry no data or another market's is no source
            if crate::data_plans::unentitled(level) {
                return None;
            }
            Some(ProductStatus {
                code,
                label: p.label.to_string(),
                rank,
                bars: p.bars.iter().map(|t| t.as_str()).collect(),
                trades: p.trades,
                depth: p.depth,
                delayed: level == Some(Level::Delayed),
            })
        })
        .collect()
}

/// The first frame: the products, and the honest note when none of them
/// offers anything to show.
pub fn status_frame(products: Vec<ProductStatus>) -> Frame {
    let catalog = gateway::md::products::products();
    let any = products.iter().any(|s| {
        catalog.iter().any(|p| p.code == s.code && (p.quotes || p.trades || p.depth > 0 || !p.bars.is_empty()))
    });
    let note = (!any).then(|| NO_SOURCE_NOTE.to_string());
    Frame::Status { products, note, session: None }
}

impl Frame {
    /// A status frame carrying the venue session (other frames are unchanged).
    pub fn with_session(self, session: Option<Session>) -> Frame {
        match self {
            Frame::Status { products, note, .. } => Frame::Status { products, note, session },
            other => other,
        }
    }
}

/// What a socket accepts from each source: only the venue's ranked, enabled
/// products, the best-ranked live one winning.
#[derive(Debug, Clone, Default)]
pub struct Sources(HashMap<String, ProductStatus>);

impl Sources {
    pub fn new(products: &[ProductStatus]) -> Self {
        Self(products.iter().map(|p| (p.code.clone(), p.clone())).collect())
    }

    fn get(&self, code: &str) -> Option<&ProductStatus> {
        self.0.get(code)
    }
}

/// Which source a stream (book or tape) currently follows.
#[derive(Default)]
struct Preferred {
    current: Option<(usize, Instant)>,
}

impl Preferred {
    /// Admit an event from a source of `rank` at `now`: the followed source,
    /// a better one, or any once the followed one went quiet.
    fn admit(&mut self, rank: usize, now: Instant) -> bool {
        match self.current {
            Some((r, at)) if rank > r && now.duration_since(at) < STALE => false,
            _ => {
                self.current = Some((rank, now));
                true
            }
        }
    }
}

/// Leading-edge throttle: the first item goes at once, then at most one per `every`.
struct Throttle {
    every: Duration,
    next: Instant,
}

impl Throttle {
    fn new(every: Duration) -> Self {
        Self { every, next: Instant::now() }
    }

    fn sent(&mut self) {
        self.next = Instant::now() + self.every;
    }
}

/// What a socket listens to.
pub struct Feeds {
    /// Trades and books of the listing; held for the socket's life (it counts as a watcher).
    pub live: Watch,
    /// The hub's latest book, taken with `live`.
    pub book: Option<BookSnapshot>,
    pub bars: broadcast::Receiver<Bar>,
    /// The live candle as of opening.
    pub bar: Option<Bar>,
    pub auth: broadcast::Receiver<AuthChanged>,
}

fn book_frame(b: &BookSnapshot, src: &ProductStatus) -> Frame {
    Frame::Book {
        bids: b.bids.iter().take(BOOK_LEVELS).copied().collect(),
        asks: b.asks.iter().take(BOOK_LEVELS).copied().collect(),
        top_only: src.depth == 1,
        delayed: b.delayed || src.delayed,
        ts: b.ts.timestamp_millis(),
    }
}

fn trade_item(t: &Trade) -> TradeItem {
    let side = t.aggressor.map(|s| match s {
        Side::Buy => "buy",
        Side::Sell => "sell",
    });
    TradeItem { p: t.price, s: t.size, side, t: t.ts.timestamp_millis() }
}

fn bar_frame(b: &Bar) -> Frame {
    Frame::Bar {
        t: b.open_time.timestamp(),
        o: b.open,
        h: b.high,
        l: b.low,
        c: b.close,
        v: b.volume,
        origin: b.origin.as_str(),
        product: b.product.clone(),
    }
}

/// Per-socket state between frames; bounded whatever the feeds do.
struct Pending {
    sources: Sources,
    book: Option<Frame>,
    book_from: Preferred,
    trades: Vec<TradeItem>,
    trades_from: Preferred,
    /// The live candle(s) not yet sent: at most the closing minute and the new one.
    bars: Vec<Bar>,
}

impl Pending {
    fn on_book(&mut self, b: &BookSnapshot) {
        let Some(src) = self.sources.get(b.source_code) else { return };
        if self.book_from.admit(src.rank, Instant::now()) {
            self.book = Some(book_frame(b, src));
        }
    }

    fn on_trade(&mut self, t: &Trade) {
        let Some(src) = self.sources.get(t.source_code) else { return };
        if self.trades_from.admit(src.rank, Instant::now()) {
            if self.trades.len() == MAX_TRADES {
                self.trades.remove(0);
            }
            self.trades.push(trade_item(t));
        }
    }

    fn on_event(&mut self, e: &MarketEvent) {
        match e {
            MarketEvent::Book(b) => self.on_book(b),
            MarketEvent::Trade(t) => self.on_trade(t),
            MarketEvent::TradeStream(_) => {}
        }
    }

    /// Latest wins per minute; a new minute keeps the previous one's final
    /// state. A bar from a product this socket does not take is dropped.
    fn on_bar(&mut self, b: Bar) {
        if self.sources.get(&b.product).is_none() {
            return;
        }
        match self.bars.last_mut() {
            Some(last) if last.open_time == b.open_time => *last = b,
            _ => {
                self.bars.push(b);
                if self.bars.len() > 2 {
                    self.bars.remove(0);
                }
            }
        }
    }
}

/// Send `status`, then the listing's frames to `out` until it closes or the
/// credential is revoked. `recheck` runs after every heartbeat and on an
/// [`AuthChanged`] for `principal_id`; `false` sends [`Frame::AuthRevoked`]
/// and ends the pump.
pub async fn pump<R, Fut>(status: Frame, sources: Sources, mut feeds: Feeds, principal_id: Uuid, out: mpsc::Sender<Frame>, mut recheck: R)
where
    R: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    if out.send(status).await.is_err() {
        return;
    }
    let mut p = Pending {
        sources,
        book: None,
        book_from: Preferred::default(),
        trades: Vec::new(),
        trades_from: Preferred::default(),
        bars: Vec::new(),
    };
    if let Some(b) = feeds.book.take() {
        p.on_book(&b);
    }
    if let Some(b) = feeds.bar.take() {
        p.on_bar(b);
    }
    let (mut book_t, mut trades_t, mut bar_t) = (Throttle::new(BOOK_EVERY), Throttle::new(TRADES_EVERY), Throttle::new(BAR_EVERY));
    let heartbeat_every = Duration::from_secs(HEARTBEAT_SECS);
    let mut heartbeat = tokio::time::interval_at(Instant::now() + heartbeat_every, heartbeat_every);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut live_open, mut bars_open, mut auth_open) = (true, true, true);

    loop {
        let frames: Vec<Frame> = tokio::select! {
            // auth first; then timers, which are only ready when due, so a
            // busy feed never starves them
            biased;
            r = feeds.auth.recv(), if auth_open => {
                match r {
                    Ok(AuthChanged { principal_id: who }) if who != principal_id => continue,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        auth_open = false;
                        continue;
                    }
                }
                if !recheck().await {
                    let _ = out.send(Frame::AuthRevoked).await;
                    return;
                }
                continue;
            }
            _ = heartbeat.tick() => {
                if out.send(Frame::Heartbeat).await.is_err() {
                    return;
                }
                if !recheck().await {
                    let _ = out.send(Frame::AuthRevoked).await;
                    return;
                }
                continue;
            }
            _ = sleep_until(book_t.next), if p.book.is_some() => {
                book_t.sent();
                p.book.take().into_iter().collect()
            }
            _ = sleep_until(trades_t.next), if !p.trades.is_empty() => {
                trades_t.sent();
                vec![Frame::Trades { items: std::mem::take(&mut p.trades) }]
            }
            _ = sleep_until(bar_t.next), if !p.bars.is_empty() => {
                bar_t.sent();
                p.bars.drain(..).map(|b| bar_frame(&b)).collect()
            }
            r = feeds.live.recv(), if live_open => {
                match r {
                    Ok(e) => {
                        p.on_event(&e);
                        // take a burst whole (up to a channel's worth, so a
                        // flood never starves the timers), so it batches into one frame
                        for _ in 0..BURST {
                            let Ok(e) = feeds.live.try_recv() else { break };
                            p.on_event(&e);
                        }
                    }
                    // lagged: skip ahead, the next book replaces the lost ones
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => live_open = false,
                }
                continue;
            }
            r = feeds.bars.recv(), if bars_open => {
                match r {
                    Ok(b) => p.on_bar(b),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => bars_open = false,
                }
                continue;
            }
            _ = out.closed() => return,
        };
        for f in frames {
            if out.send(f).await.is_err() {
                return;
            }
        }
    }
}

/// A socket's chain quotes: the instruments it asked to `watch` (an options
/// chain's visible rows), held as owner `chain:<socket-id>` at
/// [`Priority::Viewed`] and priced from the mark store.
pub struct ChainQuotes {
    owners: Owners,
    marks: MarkStore,
    owner: String,
    /// Held once the first `watch` arrives; dropping it (socket close) starts
    /// the usual [`VIEW_GRACE`].
    held: Option<Held>,
    ids: Vec<i64>,
    /// What was last sent per id, so only changes go out.
    sent: HashMap<i64, Sent>,
    refusals: RefusalLookup,
    /// Each watched option's model terms. A contract without them gets no greeks.
    terms: HashMap<i64, Terms>,
    rate: f64,
}

/// What a socket last sent for one contract: bid, ask, last, whether
/// delayed (a flip of the Delayed badge alone is a change worth sending),
/// the line refusal, and the model's IV and delta rounded to what is shown.
type Sent = (Option<f64>, Option<f64>, Option<f64>, bool, Option<Refused>, Option<(i64, i64)>);

impl ChainQuotes {
    pub fn new(owners: Owners, marks: MarkStore) -> Self {
        Self::with_refusals(owners, marks, ibkr_refusal)
    }

    /// [`ChainQuotes::new`] with another refusal lookup (for tests).
    pub fn with_refusals(owners: Owners, marks: MarkStore, refusals: RefusalLookup) -> Self {
        Self {
            owners,
            marks,
            owner: format!("chain:{}", Uuid::new_v4()),
            held: None,
            ids: Vec::new(),
            sent: HashMap::new(),
            refusals,
            terms: HashMap::new(),
            rate: crate::config::risk_free_rate(),
        }
    }

    /// The model terms of the watched options (from [`contract_terms`]).
    pub fn set_terms(&mut self, terms: HashMap<i64, Terms>) {
        self.terms = terms;
    }

    fn model(&self, id: i64, mark: &crate::marks::Mark) -> Option<ModelQuote> {
        let terms = self.terms.get(&id)?;
        let spot = spot_of(&self.marks.get_any(terms.underlying_id)?)?;
        model_quote(terms, mark, spot, self.rate, chrono::Utc::now())
    }

    /// Watch exactly `ids`. Only the first [`MAX_WATCH`] count, the rest are
    /// ignored without an error. `load` turns ids into instruments (unknown
    /// ids drop out). Ids no longer watched are unsubscribed at once; the
    /// grace period only applies when the socket closes.
    pub async fn watch<L, Fut>(&mut self, mut ids: Vec<i64>, load: L)
    where
        L: FnOnce(Vec<i64>) -> Fut,
        Fut: Future<Output = Vec<InstrumentRef>>,
    {
        ids.truncate(MAX_WATCH);
        let instruments = load(ids).await;
        self.ids = instruments.iter().map(|i| i.id).collect();
        self.sent.retain(|id, _| self.ids.contains(id));
        match &self.held {
            Some(_) => self.owners.set(&self.owner, Priority::Viewed, instruments),
            None => self.held = Some(self.owners.acquire(&self.owner, Priority::Viewed, instruments)),
        }
    }

    /// The frame for ids whose prices changed since the last one, if any.
    pub fn changed(&mut self) -> Option<Frame> {
        let mut items = Vec::new();
        for id in &self.ids {
            let refused = (self.refusals)(*id);
            let (now, model) = match self.marks.get_any(*id) {
                Some(m) => {
                    let positive = |p: f64| (p > 0.0).then_some(p);
                    let model = self.model(*id, &m);
                    // IV to 0.01 %, delta to 0.001: finer moves are not shown, so not sent.
                    let shown = model.map(|q| ((q.iv * 1e4).round() as i64, (q.delta * 1e3).round() as i64));
                    ((positive(m.bid), positive(m.ask), m.last, m.delayed, refused, shown), model)
                }
                // No mark: send a refusal, and send it again when it clears.
                None if refused.is_some() || self.sent.get(id).is_some_and(|s| s.4.is_some()) => ((None, None, None, false, refused, None), None),
                None => continue,
            };
            if self.sent.get(id) != Some(&now) {
                self.sent.insert(*id, now.clone());
                items.push(QuoteItem { id: *id, bid: now.0, ask: now.1, last: now.2, delayed: now.3, refused: now.4, model });
            }
        }
        (!items.is_empty()).then_some(Frame::Quotes { items })
    }
}

/// Shared market data owners: one per listing viewed (`view:<id>`) and one
/// per principal with an open socket (`watch:<principal>`), each held while
/// any socket holds it and let go `grace` after the last one closes.
#[derive(Clone)]
pub struct Owners {
    md: MdHandle,
    grace: Duration,
    inner: Arc<Mutex<HashMap<String, Entry>>>,
    /// When each listing's close backfill last started.
    backfills: Arc<Mutex<HashMap<i64, Instant>>>,
}

struct Entry {
    sockets: usize,
    /// Bumped on every release, so a stale grace timer does nothing.
    generation: u64,
    ids: BTreeSet<i64>,
}

/// A socket's hold on an owner; dropping it starts the grace period.
pub struct Held {
    owners: Owners,
    owner: String,
}

impl Owners {
    pub fn new(md: MdHandle, grace: Duration) -> Self {
        Self { md, grace, inner: Arc::default(), backfills: Arc::default() }
    }

    /// Whether to start a close backfill for `instrument_id` now: not when one
    /// started (and so may still be running) within [`BACKFILL_COOLDOWN`].
    /// Claims the slot when it says yes.
    pub fn backfill_due(&self, instrument_id: i64) -> bool {
        let now = Instant::now();
        let mut last = self.backfills.lock().unwrap();
        last.retain(|_, at| now.duration_since(*at) < BACKFILL_COOLDOWN);
        if last.contains_key(&instrument_id) {
            return false;
        }
        last.insert(instrument_id, now);
        true
    }

    /// The ids of `ids` whose close backfill is due (see [`Owners::backfill_due`]), claiming each.
    pub fn backfills_due(&self, ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
        ids.into_iter().filter(|id| self.backfill_due(*id)).collect()
    }

    /// Hold `owner`, wanting exactly `instruments` at `priority`.
    pub fn acquire(&self, owner: &str, priority: Priority, instruments: Vec<InstrumentRef>) -> Held {
        {
            let mut inner = self.inner.lock().unwrap();
            let e = inner.entry(owner.to_string()).or_insert(Entry { sockets: 0, generation: 0, ids: BTreeSet::new() });
            e.sockets += 1;
            Self::apply(&self.md, owner, e, priority, instruments);
        }
        Held { owners: self.clone(), owner: owner.to_string() }
    }

    /// Change what a held owner wants (a watchlist edited while open).
    pub fn set(&self, owner: &str, priority: Priority, instruments: Vec<InstrumentRef>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.get_mut(owner).filter(|e| e.sockets > 0) {
            Self::apply(&self.md, owner, e, priority, instruments);
        }
    }

    fn apply(md: &MdHandle, owner: &str, e: &mut Entry, priority: Priority, instruments: Vec<InstrumentRef>) {
        let ids: BTreeSet<i64> = instruments.iter().map(|i| i.id).collect();
        let gone: Vec<i64> = e.ids.difference(&ids).copied().collect();
        if !gone.is_empty() {
            md.unsubscribe(owner, &gone);
        }
        md.subscribe(owner, priority, instruments);
        e.ids = ids;
    }

    fn release(&self, owner: &str) {
        let generation = {
            let mut inner = self.inner.lock().unwrap();
            let Some(e) = inner.get_mut(owner) else { return };
            e.sockets = e.sockets.saturating_sub(1);
            if e.sockets > 0 {
                return;
            }
            e.generation += 1;
            e.generation
        };
        let owners = self.clone();
        let owner = owner.to_string();
        let expire = move || {
            let mut inner = owners.inner.lock().unwrap();
            if inner.get(&owner).is_some_and(|e| e.sockets == 0 && e.generation == generation) {
                inner.remove(&owner);
                owners.md.unsubscribe_owner(&owner);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                let grace = self.grace;
                rt.spawn(async move {
                    tokio::time::sleep(grace).await;
                    expire();
                });
            }
            Err(_) => expire(),
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.owners.release(&self.owner);
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StreamQuery {
    pub instrument_id: i64,
}

async fn watchlist(pool: &sqlx::PgPool, principal_id: Uuid) -> Result<Vec<InstrumentRef>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String, Option<String>, Option<String>, Option<String>)>(
        "SELECT i.id, i.symbol, i.instrument_class, i.asset_class, i.venue \
         FROM watchlist_item w JOIN instrument i ON i.id = w.instrument_id::bigint WHERE w.principal_id = $1",
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, symbol, instrument_class, asset_class, venue)| InstrumentRef { id, symbol, instrument_class, asset_class, venue })
        .collect())
}

/// The model terms of the options among `ids`: kind, strike, expiry instant (16:00 New York
/// on the expiry date when the venue gave none), underlying and its dividend yield.
pub(crate) async fn contract_terms(pool: &sqlx::PgPool, ids: &[i64]) -> HashMap<i64, Terms> {
    let rows = sqlx::query_as::<_, (i64, String, f64, chrono::DateTime<chrono::Utc>, i64, f64)>(
        "SELECT d.instrument_id, d.option_kind, d.strike_price::float8, \
                COALESCE(d.expires_at, (d.expiry_date + time '16:00') AT TIME ZONE 'America/New_York'), \
                d.underlying_id, COALESCE(u.dividend_yield, 0)::float8 \
           FROM instrument_derivative d JOIN instrument u ON u.id = d.underlying_id \
          WHERE d.instrument_id = ANY($1) AND d.option_kind IN ('CALL', 'PUT') AND d.strike_price IS NOT NULL \
            AND (d.expires_at IS NOT NULL OR d.expiry_date IS NOT NULL)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "market stream: could not load the watched options' terms");
        Vec::new()
    });
    rows.into_iter()
        .map(|(id, kind, strike, expires_at, underlying_id, div)| {
            let kind = if kind == "CALL" { risk::options::OptionKind::Call } else { risk::options::OptionKind::Put };
            (id, Terms { kind, strike, expires_at, underlying_id, div })
        })
        .collect()
}

pub(crate) async fn instruments(pool: &sqlx::PgPool, ids: Vec<i64>) -> Vec<InstrumentRef> {
    let rows = sqlx::query_as::<_, (i64, String, Option<String>, Option<String>, Option<String>)>(
        "SELECT id, symbol, instrument_class, asset_class, venue FROM instrument WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "market stream: could not load the watched instruments");
        Vec::new()
    });
    rows.into_iter().map(|(id, symbol, instrument_class, asset_class, venue)| InstrumentRef { id, symbol, instrument_class, asset_class, venue }).collect()
}

/// Live market data for a listing
///
/// WebSocket. Upgrade with `GET /market/stream?instrument_id=`; the same
/// origin and credential checks as `/updates` apply, and any signed-in
/// principal may watch any listing. JSON text frames, each with a `type`:
///
/// - `status` (always first): `{"type":"status","products":[{code,label,rank,bars,trades,depth,delayed}],"note","session"}`.
///   The venue's enabled data products in Data feeds order; `bars` lists the
///   stored tiers it serves (`1m`, `1h`, `1d`), `depth` its book levels (1 =
///   top of book only), `delayed` whether the data plan is delayed. `note` is
///   "No market data for this listing: set up a source" when none can serve it.
///   `session` is the venue's `{tz, open, close}` (IANA zone, `HH:MM`; close before
///   open means it crosses midnight), or null for a 24/7 venue or one without a calendar.
/// - `book`: `{"type":"book","bids":[[p,s]],"asks":[[p,s]],"top_only","delayed","ts"}`,
///   up to 20 levels per side, at most every 500 ms (latest wins); `ts` Unix ms.
/// - `trades`: `{"type":"trades","items":[{p,s,side,t}]}`, batched per 250 ms;
///   `side` the aggressor (`buy`/`sell`/null), `t` Unix ms.
/// - `bar`: `{"type":"bar","t","o","h","l","c","v","origin","product"}`, the
///   live 1m candle on change, at most once a second; `t` Unix seconds.
/// - `quotes`: `{"type":"quotes","items":[{id,bid,ask,last,delayed}]}`, only
///   the watched instruments whose prices changed, at most once a second; a
///   side without a price is null; `delayed` is the mark's own flag.
/// - `heartbeat`: every 15 s.
///
/// The client may send `{"type":"watch","instrument_ids":[…]}` to choose the
/// instruments (an options chain's visible rows) it wants `quotes` for. Each
/// `watch` replaces the previous set; only the first 50 ids count, the rest
/// are ignored. They are kept priced while watched and for 30 s after the
/// socket closes.
///
/// The credential is re-checked every 15 s; once revoked the socket closes
/// with reason `{"type":"auth_revoked"}`. The listing stays subscribed 30 s
/// after its last socket closes.
#[utoipa::path(
    get, path = "/market/stream", tag = "market",
    params(StreamQuery),
    responses(
        (status = 101, description = "Switching to the WebSocket"),
        (status = 401, description = "The credential cannot be re-checked"),
        (status = 403, description = "Browser upgrade from a foreign origin"),
        (status = 404, description = "Unknown instrument"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn ws_market_stream(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(q): Query<StreamQuery>,
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    if !upgrade_allowed(&headers, state.session_config.public_base_url.as_deref()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(credential) = socket_credential(&auth, &headers, &state.session_config.cookie_policy) else {
        tracing::warn!(principal_id = %auth.principal_id, auth_method = ?auth.auth_method,
            "market stream refused: its credential cannot be re-checked");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let pool = state.pool().clone();
    let inst = match crate::bars::instrument(&pool, q.instrument_id).await {
        Ok(Some(i)) => i,
        Ok(None) => return (StatusCode::NOT_FOUND, "unknown instrument").into_response(),
        Err(e) => return crate::handlers::internal("failed to load the instrument", e).into_response(),
    };
    let entitlements = crate::data_plans::entitlements(&pool).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "market stream: could not read data plans; nothing marked delayed");
        HashMap::new()
    });
    let listed = venue_products(inst.venue.as_deref(), &state.venue_policy().current(), &entitlements);
    let sources = Sources::new(&listed);
    let session = match state.calendars().get(&pool).await {
        Ok(cals) => Session::of(inst.venue.as_deref().and_then(|v| cals.get(v))),
        Err(e) => {
            tracing::warn!(error = ?e, "market stream: no venue calendars; VWAP resets per UTC day");
            None
        }
    };
    let status = status_frame(listed).with_session(session);

    let owners = state.market_owners().clone();
    let view = owners.acquire(&format!("view:{}", inst.id), Priority::Viewed, vec![inst.clone()]);
    let watch_owner = format!("watch:{}", auth.principal_id);
    let watched = watchlist(&pool, auth.principal_id).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "market stream: could not read the watchlist");
        Vec::new()
    });
    // the header's change % needs the previous close, for the viewed listing
    // and the watched ones; backfill fetches only missing sessions, and a
    // listing is asked about at most once per cooldown
    let backfill = {
        let (pool, closes, policy, owners) = (pool.clone(), state.close_sources().clone(), state.venue_policy().clone(), owners.clone());
        move |ids: Vec<i64>| {
            let due = owners.backfills_due(ids);
            if !due.is_empty() {
                tokio::spawn(crate::closes::backfill(pool.clone(), closes.clone(), policy.clone(), due, chrono::Utc::now()));
            }
        }
    };
    backfill(std::iter::once(inst.id).chain(watched.iter().map(|i| i.id)).collect());
    let watch = owners.acquire(&watch_owner, Priority::Watchlist, watched);

    // subscribe before the handshake completes, so nothing published in between is missed
    let (live, book) = state.market_data().live().watch_with_book(inst.id);
    let feeds = Feeds {
        live,
        book,
        bars: state.live_bars().subscribe(inst.id),
        bar: state.live_bars().current(inst.id),
        auth: state.event_bus().subscribe_auth(),
    };
    let chain = ChainQuotes::new(owners.clone(), state.marks().clone());
    let chain_pool = pool.clone();
    let principal_id = auth.principal_id;
    let recheck = move || {
        let (pool, credential, owners, watch_owner, backfill) = (pool.clone(), credential.clone(), owners.clone(), watch_owner.clone(), backfill.clone());
        async move {
            if !credential.recheck(&pool, principal_id).await {
                return false;
            }
            // pick up watchlist edits; a DB hiccup keeps the last set
            if let Ok(w) = watchlist(&pool, principal_id).await {
                backfill(w.iter().map(|i| i.id).collect());
                owners.set(&watch_owner, Priority::Watchlist, w);
            }
            true
        }
    };
    ws.on_upgrade(move |socket| async move {
        serve_socket(socket, status, sources, feeds, principal_id, recheck, chain, chain_pool).await;
        drop((view, watch));
    })
}

#[allow(clippy::too_many_arguments)]
async fn serve_socket<R, Fut>(
    socket: WebSocket,
    status: Frame,
    sources: Sources,
    feeds: Feeds,
    principal_id: Uuid,
    recheck: R,
    mut chain: ChainQuotes,
    pool: sqlx::PgPool,
) where
    R: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    let (tx, mut frames) = mpsc::channel(16);
    let pumping = tokio::spawn(pump(status, sources, feeds, principal_id, tx, recheck));
    let (mut sink, mut incoming) = socket.split();
    let mut quotes_tick = tokio::time::interval(QUOTES_EVERY);
    quotes_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = quotes_tick.tick() => {
                if let Some(f) = chain.changed() {
                    let text = serde_json::to_string(&f).expect("a frame always serializes");
                    if sink.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
            }
            f = frames.recv() => {
                let Some(f) = f else { break };
                if f == Frame::AuthRevoked {
                    let frame = axum::extract::ws::CloseFrame {
                        code: axum::extract::ws::close_code::POLICY,
                        reason: AUTH_REVOKED_REASON.into(),
                    };
                    let _ = sink.send(Message::Close(Some(frame))).await;
                    break;
                }
                let text = serde_json::to_string(&f).expect("a frame always serializes");
                if sink.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
            m = incoming.next() => match m {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(Message::Text(text))) => {
                    // anything we do not understand is ignored
                    if let Ok(ClientMessage::Watch { instrument_ids }) = serde_json::from_str(&text) {
                        let terms = contract_terms(&pool, &instrument_ids).await;
                        chain.watch(instrument_ids, |ids| instruments(&pool, ids)).await;
                        chain.set_terms(terms);
                    }
                }
                Some(Ok(_)) => {}
            },
        }
    }
    pumping.abort();
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use chrono::{TimeZone, Utc};
    use gateway::md::bars::BarOrigin;
    use gateway::md::live::LiveHub;
    use gateway::md::MarketDataGateway;
    use gateway::stream_health::StreamHealthRegistry;

    use super::*;
    use crate::data_plans::Source;

    const BIN: &str = "BINANCE";

    fn policy() -> VenuePolicy {
        VenuePolicy::from_rows(&[("BINANCE", BIN, 0, true), ("XNAS", "IBKR_TWS", 0, false)])
    }

    fn sources() -> Sources {
        Sources::new(&venue_products(Some("BINANCE"), &policy(), &HashMap::new()))
    }

    fn book(bid: f64) -> BookSnapshot {
        BookSnapshot { instrument_id: 1, bids: vec![(bid, 1.0)], asks: vec![(bid + 1.0, 2.0)], ts: Utc::now(), source_code: BIN, delayed: false }
    }

    fn trade(price: f64) -> MarketEvent {
        MarketEvent::Trade(Trade { instrument_id: 1, price, size: 1.0, aggressor: Some(Side::Buy), ts: Utc::now(), source_code: BIN })
    }

    struct Rig {
        hub: LiveHub,
        bars: broadcast::Sender<Bar>,
        auth: broadcast::Sender<AuthChanged>,
        revoked: Arc<AtomicBool>,
        rx: mpsc::Receiver<Frame>,
    }

    fn start(first_book: Option<BookSnapshot>) -> Rig {
        let hub = LiveHub::new();
        if let Some(b) = first_book {
            hub.sink().send(MarketEvent::Book(b));
        }
        let (live, book) = hub.watch_with_book(1);
        let bars = broadcast::channel(16).0;
        let auth = broadcast::channel(16).0;
        let feeds = Feeds { live, book, bars: bars.subscribe(), bar: None, auth: auth.subscribe() };
        let revoked = Arc::new(AtomicBool::new(false));
        let r = revoked.clone();
        let (out, rx) = mpsc::channel(64);
        let status = status_frame(venue_products(Some("BINANCE"), &policy(), &HashMap::new()));
        tokio::spawn(pump(status, sources(), feeds, Uuid::nil(), out, move || {
            let r = r.clone();
            async move { !r.load(Ordering::SeqCst) }
        }));
        Rig { hub, bars, auth, revoked, rx }
    }

    fn drain(rx: &mut mpsc::Receiver<Frame>) -> Vec<Frame> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn first_frame_is_status() {
        let mut rig = start(Some(book(100.0)));
        let first = rig.rx.recv().await.unwrap();
        let Frame::Status { products, note, .. } = first else { panic!("first frame {first:?}") };
        assert_eq!(note, None);
        assert_eq!(products.len(), 1);
        assert_eq!((products[0].code.as_str(), products[0].rank, products[0].trades, products[0].depth), (BIN, 0, true, 20));
        assert_eq!(products[0].bars, ["1m", "1h", "1d"]);
        // then the hub's snapshot, without waiting for a new book
        let Some(Frame::Book { bids, top_only, .. }) = rig.rx.recv().await else { panic!("book after status") };
        assert_eq!((bids, top_only), (vec![(100.0, 1.0)], false));
    }

    #[tokio::test(start_paused = true)]
    async fn book_frames_are_throttled_to_two_per_second() {
        let mut rig = start(None);
        rig.rx.recv().await.unwrap(); // status
        let sink = rig.hub.sink();
        let mut got = Vec::new();
        for i in 0..40 {
            sink.send(MarketEvent::Book(book(i as f64)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            got.extend(drain(&mut rig.rx));
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        got.extend(drain(&mut rig.rx));
        let bids: Vec<f64> = got
            .iter()
            .filter_map(|f| match f {
                Frame::Book { bids, .. } => Some(bids[0].0),
                _ => None,
            })
            .collect();
        // 2 s of books → one at once, then one per 500 ms
        assert!((4..=5).contains(&bids.len()), "{bids:?}");
        assert_eq!(bids.last(), Some(&39.0), "latest wins");
    }

    #[tokio::test(start_paused = true)]
    async fn trades_are_batched() {
        let mut rig = start(None);
        rig.rx.recv().await.unwrap(); // status
        let sink = rig.hub.sink();
        for i in 0..10 {
            sink.send(trade(i as f64));
        }
        let Some(Frame::Trades { items }) = rig.rx.recv().await else { panic!("trades") };
        assert_eq!(items.len(), 10, "a burst is one frame");
        assert_eq!((items[0].side, items[9].p), (Some("buy"), 9.0));
        // the next trickle waits for the batch window
        tokio::time::sleep(Duration::from_millis(50)).await;
        for i in 0..3 {
            sink.send(trade(i as f64));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(drain(&mut rig.rx).is_empty(), "held until 250 ms after the last batch");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let Some(Frame::Trades { items }) = rig.rx.recv().await else { panic!("second batch") };
        assert_eq!(items.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn sources_outside_the_venue_ranking_are_dropped_and_the_best_wins() {
        const GLBX: &str = "DATABENTO_GLBX_MDP3";
        let policy = VenuePolicy::from_rows(&[("XCME", GLBX, 0, true), ("XCME", "IBKR_TWS", 1, true)]);
        let listed = venue_products(Some("XCME"), &policy, &HashMap::new());
        assert_eq!(listed.iter().map(|s| s.code.as_str()).collect::<Vec<_>>(), [GLBX, "IBKR_TWS"]);
        let mut p = Pending {
            sources: Sources::new(&listed),
            book: None,
            book_from: Preferred::default(),
            trades: Vec::new(),
            trades_from: Preferred::default(),
            bars: Vec::new(),
        };
        let at = |code: &'static str, bid: f64| BookSnapshot { source_code: code, ..book(bid) };
        let bid = |p: &Pending| match &p.book {
            Some(Frame::Book { bids, .. }) => Some(bids[0].0),
            _ => None,
        };
        p.on_book(&at(BIN, 1.0));
        assert_eq!(bid(&p), None, "a product not ranked for the venue never shows");
        p.on_book(&at("IBKR_TWS", 2.0));
        assert!(matches!(&p.book, Some(Frame::Book { top_only: true, .. })), "IBKR is top of book only");
        p.on_book(&at(GLBX, 3.0));
        assert_eq!(bid(&p), Some(3.0), "a better rank takes over");
        p.on_book(&at("IBKR_TWS", 4.0));
        assert_eq!(bid(&p), Some(3.0), "the worse rank waits");
        tokio::time::advance(STALE).await;
        p.on_book(&at("IBKR_TWS", 5.0));
        assert_eq!(bid(&p), Some(5.0), "once the best went quiet");
        // live bars: only from a product this socket takes
        let bar = |product: &str| Bar {
            open_time: Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap(),
            open: 1.0,
            high: 1.0,
            low: 1.0,
            close: 1.0,
            volume: None,
            origin: BarOrigin::Built,
            product: product.into(),
        };
        p.on_bar(bar(BIN));
        assert!(p.bars.is_empty(), "a bar of a product not ranked (or not entitled) for the venue is dropped");
        p.on_bar(bar("IBKR_TWS"));
        assert_eq!(p.bars.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bar_updates_go_at_most_once_a_second_keeping_a_closed_minute() {
        let mut rig = start(None);
        rig.rx.recv().await.unwrap(); // status
        let bar = |m: u32, c: f64| Bar {
            open_time: Utc.with_ymd_and_hms(2026, 12, 1, 10, m, 0).unwrap(),
            open: 1.0,
            high: c,
            low: 1.0,
            close: c,
            volume: Some(1.0),
            origin: BarOrigin::Built,
            product: BIN.into(),
        };
        rig.bars.send(bar(0, 2.0)).unwrap();
        let Some(Frame::Bar { c, origin, .. }) = rig.rx.recv().await else { panic!("bar") };
        assert_eq!((c, origin), (2.0, "built"));
        rig.bars.send(bar(0, 3.0)).unwrap();
        rig.bars.send(bar(0, 4.0)).unwrap();
        rig.bars.send(bar(1, 5.0)).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(drain(&mut rig.rx).is_empty());
        tokio::time::sleep(Duration::from_millis(600)).await;
        let closes: Vec<(i64, f64)> = drain(&mut rig.rx)
            .into_iter()
            .filter_map(|f| match f {
                Frame::Bar { t, c, .. } => Some((t, c)),
                _ => None,
            })
            .collect();
        let t0 = bar(0, 0.0).open_time.timestamp();
        assert_eq!(closes, [(t0, 4.0), (t0 + 60, 5.0)], "the closing minute's final state, then the new one");
    }

    #[tokio::test(start_paused = true)]
    async fn revoked_credential_ends_the_stream() {
        let mut rig = start(None);
        rig.rx.recv().await.unwrap(); // status
        rig.revoked.store(true, Ordering::SeqCst);
        rig.auth.send(AuthChanged { principal_id: Uuid::nil() }).unwrap();
        assert_eq!(rig.rx.recv().await, Some(Frame::AuthRevoked));
        assert_eq!(rig.rx.recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_rechecks_the_credential() {
        let mut rig = start(None);
        rig.rx.recv().await.unwrap(); // status
        rig.revoked.store(true, Ordering::SeqCst); // nobody announces it
        tokio::time::sleep(Duration::from_secs(HEARTBEAT_SECS - 1)).await;
        assert!(drain(&mut rig.rx).is_empty());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(drain(&mut rig.rx), [Frame::Heartbeat, Frame::AuthRevoked]);
    }

    #[test]
    fn status_session_comes_from_the_venue_calendar() {
        use crate::venue_calendar::VenueCalendar;
        let t = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let cme = VenueCalendar { tz: chrono_tz::America::Chicago, open: Some(t(17, 0)), close: Some(t(16, 0)), holidays: Default::default(), closed: false };
        let crypto = VenueCalendar { tz: chrono_tz::UTC, open: None, close: None, holidays: Default::default(), closed: false };
        assert_eq!(Session::of(Some(&cme)), Some(Session { tz: "America/Chicago".into(), open: "17:00".into(), close: "16:00".into() }));
        assert_eq!(Session::of(Some(&crypto)), None, "24/7");
        assert_eq!(Session::of(None), None, "no calendar");
        let json = serde_json::to_value(status_frame(vec![]).with_session(Session::of(Some(&cme)))).unwrap();
        assert_eq!(json["session"], serde_json::json!({ "tz": "America/Chicago", "open": "17:00", "close": "16:00" }));
        assert!(serde_json::to_value(status_frame(vec![])).unwrap()["session"].is_null());
    }

    #[test]
    fn no_source_note() {
        let none = status_frame(venue_products(Some("XNAS"), &policy(), &HashMap::new()));
        assert_eq!(none, Frame::Status { products: vec![], note: Some(NO_SOURCE_NOTE.into()), session: None }, "a disabled product is no source");
        let unknown_venue = status_frame(venue_products(None, &policy(), &HashMap::new()));
        assert!(matches!(unknown_venue, Frame::Status { note: Some(_), .. }));
        let json = serde_json::to_value(&none).unwrap();
        assert_eq!(json["type"], "status");
        assert_eq!(json["note"], NO_SOURCE_NOTE);
    }

    #[test]
    fn delayed_follows_the_data_plan() {
        let ev = Evidence { level: Level::Delayed, source: Source::Manual, plan: None, reason: String::new(), at: Utc::now() };
        let ents = HashMap::from([((BIN.to_string(), "BINANCE".to_string()), ev)]);
        let listed = venue_products(Some("BINANCE"), &policy(), &ents);
        assert!(listed[0].delayed);
        let b = book_frame(&book(1.0), &listed[0]);
        assert!(matches!(b, Frame::Book { delayed: true, .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn other_market_entitlement_is_not_streamed() {
        const GLBX: &str = "DATABENTO_GLBX_MDP3";
        let policy = VenuePolicy::from_rows(&[("XCME", GLBX, 0, true), ("XCME", "IBKR_TWS", 1, true)]);
        let ev = |level| Evidence { level, source: Source::Manual, plan: None, reason: String::new(), at: Utc::now() };
        for level in [Level::OtherMarket, Level::None] {
            let ents = HashMap::from([((GLBX.to_string(), "XCME".to_string()), ev(level))]);
            let listed = venue_products(Some("XCME"), &policy, &ents);
            assert_eq!(listed.iter().map(|s| s.code.as_str()).collect::<Vec<_>>(), ["IBKR_TWS"], "{level:?}");
            let mut p = Pending {
                sources: Sources::new(&listed),
                book: None,
                book_from: Preferred::default(),
                trades: Vec::new(),
                trades_from: Preferred::default(),
                bars: Vec::new(),
            };
            p.on_book(&BookSnapshot { source_code: GLBX, ..book(1.0) });
            p.on_trade(&Trade { instrument_id: 1, price: 1.0, size: 1.0, aggressor: None, ts: Utc::now(), source_code: GLBX });
            assert_eq!((p.book.is_none(), p.trades.len()), (true, 0), "{level:?}: its events never reach the socket");
        }
        // unknown or delayed entitlements still count
        let ents = HashMap::from([((GLBX.to_string(), "XCME".to_string()), ev(Level::Delayed))]);
        assert_eq!(venue_products(Some("XCME"), &policy, &ents).len(), 2);
        let none_left = VenuePolicy::from_rows(&[("XCME", GLBX, 0, true)]);
        let ents = HashMap::from([((GLBX.to_string(), "XCME".to_string()), ev(Level::OtherMarket))]);
        assert!(matches!(status_frame(venue_products(Some("XCME"), &none_left, &ents)), Frame::Status { note: Some(_), .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_is_not_repeated_within_cooldown() {
        let owners = Owners::new(md(), VIEW_GRACE);
        assert!(owners.backfill_due(1), "the first open backfills");
        assert!(!owners.backfill_due(1), "a reload right after does not");
        assert!(owners.backfill_due(2), "another listing is independent");
        tokio::time::advance(BACKFILL_COOLDOWN - Duration::from_secs(1)).await;
        assert!(!owners.backfill_due(1), "still within the cooldown");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(owners.backfill_due(1), "asked again once the cooldown passed");
        // a viewed listing and its watchlist together: each due once
        assert_eq!(owners.backfills_due([1, 3, 4, 3]), [3, 4]);
        assert!(owners.backfills_due([3, 4]).is_empty(), "the watchlist re-read within the cooldown asks nothing");
    }

    #[test]
    fn frames_serialize_as_documented() {
        let b = Frame::Book { bids: vec![(1.0, 2.0)], asks: vec![], top_only: true, delayed: false, ts: 5 };
        assert_eq!(
            serde_json::to_value(&b).unwrap(),
            serde_json::json!({"type":"book","bids":[[1.0,2.0]],"asks":[],"top_only":true,"delayed":false,"ts":5})
        );
        let t = Frame::Trades { items: vec![TradeItem { p: 1.0, s: 2.0, side: None, t: 3 }] };
        assert_eq!(serde_json::to_value(&t).unwrap(), serde_json::json!({"type":"trades","items":[{"p":1.0,"s":2.0,"side":null,"t":3}]}));
    }

    fn md() -> MdHandle {
        MarketDataGateway::new(StreamHealthRegistry::new()).0.handle()
    }

    fn inst(id: i64) -> InstrumentRef {
        InstrumentRef { id, symbol: format!("S{id}"), instrument_class: None, asset_class: None, venue: Some("BINANCE".into()) }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_within_grace_keeps_subscription() {
        let md = md();
        let owners = Owners::new(md.clone(), VIEW_GRACE);
        let held = owners.acquire("view:1", Priority::Viewed, vec![inst(1)]);
        assert_eq!(md.priority(1), Some(Priority::Viewed));
        drop(held);
        tokio::time::sleep(Duration::from_secs(10)).await;
        let again = owners.acquire("view:1", Priority::Viewed, vec![inst(1)]);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(md.priority(1), Some(Priority::Viewed), "the first close's timer must not fire");
        drop(again);
    }

    #[tokio::test(start_paused = true)]
    async fn release_after_grace() {
        let md = md();
        let owners = Owners::new(md.clone(), VIEW_GRACE);
        let a = owners.acquire("view:1", Priority::Viewed, vec![inst(1)]);
        let b = owners.acquire("view:1", Priority::Viewed, vec![inst(1)]);
        drop(a);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(md.priority(1), Some(Priority::Viewed), "another socket still views it");
        drop(b);
        tokio::time::sleep(Duration::from_secs(29)).await;
        assert_eq!(md.priority(1), Some(Priority::Viewed));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(md.priority(1), None);
    }

    #[tokio::test(start_paused = true)]
    async fn watchlist_owner_tied_to_open_sockets() {
        let md = md();
        let owners = Owners::new(md.clone(), VIEW_GRACE);
        let p = format!("watch:{}", Uuid::nil());
        let a = owners.acquire(&p, Priority::Watchlist, vec![inst(1), inst(2)]);
        let b = owners.acquire(&p, Priority::Watchlist, vec![inst(1), inst(2)]);
        assert_eq!(md.wanted_ids(), [1, 2]);
        // an edited watchlist drops the removed row
        owners.set(&p, Priority::Watchlist, vec![inst(2)]);
        assert_eq!(md.wanted_ids(), [2]);
        drop(a);
        tokio::time::sleep(VIEW_GRACE * 2).await;
        assert_eq!(md.priority(2), Some(Priority::Watchlist), "the principal still has a socket open");
        drop(b);
        tokio::time::sleep(VIEW_GRACE + Duration::from_secs(1)).await;
        assert!(md.wanted_ids().is_empty(), "no socket, no watchlist lines");
        owners.set(&p, Priority::Watchlist, vec![inst(3)]);
        assert!(md.wanted_ids().is_empty(), "a late refresh never resurrects a released owner");
    }

    fn call_terms(underlying_id: i64, years: f64) -> Terms {
        Terms {
            kind: risk::options::OptionKind::Call,
            strike: 100.0,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds((years * 365.0 * 86_400.0) as i64),
            underlying_id,
            div: 0.0,
        }
    }

    #[test]
    fn the_model_solves_iv_from_the_mid_and_falls_back_to_the_last() {
        let now = chrono::Utc::now();
        let terms = call_terms(9, 1.0);
        // Haug's at-the-money call: 10.4506 at 20 % volatility and a 5 % rate.
        let two_sided = crate::marks::Mark { bid: 10.40, ask: 10.5012, last: None, ts: now, source: "T", delayed: false };
        let q = model_quote(&terms, &two_sided, 100.0, 0.05, now).unwrap();
        assert_eq!(q.from, "mid");
        assert!((q.iv - 0.2).abs() < 1e-4, "{}", q.iv);
        assert!((q.delta - 0.6368).abs() < 1e-3, "{}", q.delta);
        let last_only = crate::marks::Mark { bid: 0.0, ask: 0.0, last: Some(10.4506), ..two_sided };
        assert_eq!(model_quote(&terms, &last_only, 100.0, 0.05, now).unwrap().from, "last");
        let no_price = crate::marks::Mark { last: None, ..last_only };
        assert_eq!(model_quote(&terms, &no_price, 100.0, 0.05, now), None);
        // Below intrinsic value: no volatility gives it.
        assert_eq!(model_quote(&terms, &two_sided, 150.0, 0.05, now), None);
    }

    #[tokio::test(start_paused = true)]
    async fn chain_quotes_carry_greeks_once_the_underlying_has_a_price() {
        let (mut chain, _, marks) = chain();
        chain.watch(vec![1], load).await;
        chain.set_terms(HashMap::from([(1, call_terms(9, 0.5))]));
        marks.set(1, 6.0, 6.2, None, "T", false);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        assert_eq!(items[0].model, None, "no underlying price yet");
        marks.set(9, 99.9, 100.1, None, "T", false);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("the underlying's price is a change") };
        let model = items[0].model.expect("greeks");
        assert!(model.iv > 0.0 && model.delta > 0.4 && model.delta < 0.7, "{model:?}");
        assert_eq!(chain.changed(), None, "nothing moved");
    }

    fn chain() -> (ChainQuotes, MdHandle, MarkStore) {
        let md = md();
        let marks = MarkStore::new();
        (ChainQuotes::new(Owners::new(md.clone(), VIEW_GRACE), marks.clone()), md, marks)
    }

    thread_local! {
        static REFUSALS: std::cell::RefCell<HashMap<i64, Refused>> = Default::default();
    }

    fn fake_refusal(id: i64) -> Option<Refused> {
        REFUSALS.with(|r| r.borrow().get(&id).cloned())
    }

    fn refuse(id: i64, code: Option<i32>, message: &str) {
        REFUSALS.with(|r| r.borrow_mut().insert(id, Refused { code, message: message.into() }));
    }

    fn unrefuse(id: i64) {
        REFUSALS.with(|r| r.borrow_mut().remove(&id));
    }

    fn refusing_chain() -> (ChainQuotes, MarkStore) {
        REFUSALS.with(|r| r.borrow_mut().clear());
        let marks = MarkStore::new();
        (ChainQuotes::with_refusals(Owners::new(md(), VIEW_GRACE), marks.clone(), fake_refusal), marks)
    }

    async fn load(ids: Vec<i64>) -> Vec<InstrumentRef> {
        ids.into_iter().map(inst).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn watch_subscribes_as_viewed() {
        let (mut chain, md, _) = chain();
        chain.watch(vec![1, 2], load).await;
        assert_eq!(md.priority(1), Some(Priority::Viewed));
        assert_eq!(md.priority(2), Some(Priority::Viewed));
        drop(chain);
        tokio::time::sleep(VIEW_GRACE / 2).await;
        assert_eq!(md.priority(1), Some(Priority::Viewed), "kept through the grace period");
        tokio::time::sleep(VIEW_GRACE).await;
        assert!(md.wanted_ids().is_empty(), "released after the grace");
    }

    #[tokio::test(start_paused = true)]
    async fn changing_watch_set_releases_old_ids() {
        let (mut chain, md, _) = chain();
        chain.watch(vec![1, 2], load).await;
        chain.watch(vec![2, 3], load).await;
        assert_eq!(md.wanted_ids(), [2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_caps_at_fifty() {
        let (mut chain, md, _) = chain();
        chain.watch((1..=60).collect(), load).await;
        assert_eq!(md.wanted_ids(), (1..=50).collect::<Vec<i64>>());
    }

    #[tokio::test(start_paused = true)]
    async fn quotes_frame_throttled_and_only_changed() {
        let (mut chain, _, marks) = chain();
        chain.watch(vec![1, 2], load).await;
        assert_eq!(chain.changed(), None, "no marks yet");
        marks.set(1, 1.0, 1.5, Some(1.2), "T", true);
        marks.set(2, 0.0, 0.0, Some(9.0), "T", false);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        assert_eq!(
            items,
            vec![
                QuoteItem { id: 1, bid: Some(1.0), ask: Some(1.5), last: Some(1.2), delayed: true, refused: None, model: None },
                QuoteItem { id: 2, bid: None, ask: None, last: Some(9.0), delayed: false, refused: None, model: None },
            ]
        );
        assert_eq!(chain.changed(), None, "nothing changed, nothing sent");
        marks.set(2, 8.0, 9.0, Some(9.0), "T", false);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [2], "only the changed id");
        assert_eq!(
            serde_json::to_value(Frame::Quotes { items }).unwrap(),
            serde_json::json!({"type":"quotes","items":[{"id":2,"bid":8.0,"ask":9.0,"last":9.0,"delayed":false,"refused":null}]})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_flip_alone_is_sent() {
        let (mut chain, _, marks) = chain();
        chain.watch(vec![1], load).await;
        marks.set(1, 1.0, 1.5, Some(1.2), "T", true);
        assert!(chain.changed().is_some());
        // Same prices, now live: the Delayed badge must go.
        marks.set(1, 1.0, 1.5, Some(1.2), "T", false);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        assert_eq!(items, vec![QuoteItem { id: 1, bid: Some(1.0), ask: Some(1.5), last: Some(1.2), delayed: false, refused: None, model: None }]);
    }

    const NO_SUB: &str = "IBKR: no market data subscription";

    #[tokio::test(start_paused = true)]
    async fn refused_line_without_a_mark_sends_the_refusal() {
        let (mut chain, _) = refusing_chain();
        chain.watch(vec![1], load).await;
        refuse(1, Some(354), NO_SUB);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        let refused = Some(Refused { code: Some(354), message: NO_SUB.into() });
        assert_eq!(items, vec![QuoteItem { id: 1, bid: None, ask: None, last: None, delayed: false, refused, model: None }]);
    }

    #[tokio::test(start_paused = true)]
    async fn unchanged_refusal_sends_nothing() {
        let (mut chain, _) = refusing_chain();
        chain.watch(vec![1], load).await;
        refuse(1, Some(354), NO_SUB);
        assert!(chain.changed().is_some());
        assert_eq!(chain.changed(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_clears_when_the_line_opens() {
        let (mut chain, marks) = refusing_chain();
        chain.watch(vec![1], load).await;
        refuse(1, Some(354), NO_SUB);
        assert!(chain.changed().is_some());
        unrefuse(1);
        marks.set(1, 1.0, 1.5, Some(1.2), "T", false);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        assert_eq!(items, vec![QuoteItem { id: 1, bid: Some(1.0), ask: Some(1.5), last: Some(1.2), delayed: false, refused: None, model: None }]);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_clears_without_a_mark() {
        let (mut chain, _) = refusing_chain();
        chain.watch(vec![1], load).await;
        refuse(1, Some(354), NO_SUB);
        assert!(chain.changed().is_some());
        unrefuse(1);
        let Some(Frame::Quotes { items }) = chain.changed() else { panic!("expected quotes") };
        assert_eq!(items, vec![QuoteItem { id: 1, bid: None, ask: None, last: None, delayed: false, refused: None, model: None }]);
        assert_eq!(chain.changed(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn no_mark_and_no_refusal_sends_nothing() {
        let (mut chain, _) = refusing_chain();
        chain.watch(vec![1], load).await;
        assert_eq!(chain.changed(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_without_a_code_serialises_null() {
        let (mut chain, _) = refusing_chain();
        chain.watch(vec![1], load).await;
        refuse(1, None, "IBKR line limit");
        let frame = chain.changed().unwrap();
        assert_eq!(
            serde_json::to_value(frame).unwrap(),
            serde_json::json!({"type":"quotes","items":[{"id":1,"bid":null,"ask":null,"last":null,"delayed":false,
                "refused":{"code":null,"message":"IBKR line limit"}}]})
        );
    }

    /// A pool on the disposable test database (never the `.env` one).
    async fn isolated_pool() -> sqlx::PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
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

    /// Against a migrated database: the real route answers 404 for an unknown
    /// listing, and otherwise sends status first and holds the listing and the
    /// principal's watchlist while the socket is open.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn socket_sends_status_and_holds_view_and_watchlist() {
        use crate::handlers::tests::{seed_instrument, seed_principal, test_app_state};

        let pool = isolated_pool().await;
        let (me, code) = seed_principal(&pool, "mkt-stream").await;
        let viewed = seed_instrument(&pool, "MS").await;
        let listed = seed_instrument(&pool, "MW").await;
        sqlx::query("INSERT INTO watchlist_item (principal_id, instrument_id) VALUES ($1, $2)")
            .bind(me)
            .bind(listed.to_string())
            .execute(&pool)
            .await
            .unwrap();
        let state = test_app_state(pool);
        let md = state.market_data().handle();
        let auth = AuthContext { auth_method: crate::auth::AuthMethod::HostCli, ..AuthContext::machine(me, code) };
        let app = axum::Router::new()
            .route("/market/stream", axum::routing::get(ws_market_stream))
            .layer(axum::Extension(auth))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let unknown = tokio_tungstenite::connect_async(format!("ws://{addr}/market/stream?instrument_id=-1")).await;
        assert!(
            matches!(unknown, Err(tokio_tungstenite::tungstenite::Error::Http(ref r)) if r.status() == StatusCode::NOT_FOUND),
            "{unknown:?}"
        );

        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/market/stream?instrument_id={viewed}")).await.expect("connect");
        let first = tokio::time::timeout(Duration::from_secs(2), socket.next()).await.unwrap().unwrap().unwrap();
        let json: serde_json::Value = serde_json::from_str(&first.into_text().unwrap()).unwrap();
        assert_eq!(json["type"], "status", "{json}");
        assert_eq!(md.priority(viewed), Some(Priority::Viewed));
        assert_eq!(md.priority(listed), Some(Priority::Watchlist));
    }
}
