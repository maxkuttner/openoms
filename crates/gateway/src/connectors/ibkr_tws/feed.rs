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

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use dataprovider::{DataProvider, FeedHealth, FeedSymbology, InstrumentFilter, InstrumentRef, LiveQuoteFeed, ProviderError, Quote, SymbolAdds};
use futures_util::stream::{BoxStream, SelectAll};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::client::{SecType, TickField, TwsClient, TwsError, TwsTick};
use super::exchanges;
use crate::md::closes::{CloseKind, CloseSource};

/// The product code (and `Quote.source_code`) of IBKR market data.
pub const SOURCE_CODE: &str = "IBKR_TWS";
/// Its supervisor's name in the stream registry and logs.
pub const LABEL: &str = "IBKR_TWS/QUOTES";
/// The `StreamRegistry` key of the running quote session.
pub const STREAM_CODE: &str = "ibkr-tws-quotes";
/// Simultaneous market-data lines the OMS takes. IBKR grants 100 by default
/// (more with commissions or booster packs); the rest stay free for TWS itself.
pub const IBKR_MAX_LINES: usize = 90;
/// Why a held listing has no IBKR line.
pub const LINE_LIMIT_REASON: &str = "IBKR line limit";
/// IBKR's historical-data pacing: at most this many requests per window …
pub const HISTORY_MAX_REQUESTS: usize = 60;
const HISTORY_WINDOW: Duration = Duration::from_secs(600);
/// … and no identical request within this gap.
const HISTORY_IDENTICAL_GAP: Duration = Duration::from_secs(15);
/// How often a quote session checks that its client is still connected.
const CONNECTED_CHECK: Duration = Duration::from_secs(15);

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

/// What the core knows of instruments' IBKR contracts, by instrument id.
/// Unloaded until the core first fills it.
#[derive(Default)]
pub struct Listings(RwLock<Option<HashMap<i64, IbkrListing>>>);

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
    /// Replace everything known (the core's latest read).
    pub fn replace(&self, listings: HashMap<i64, IbkrListing>) {
        *self.0.write().unwrap() = Some(listings);
    }

    pub fn get(&self, instrument_id: i64) -> Lookup {
        match self.0.read().unwrap().as_ref() {
            None => Lookup::NotLoaded,
            Some(m) => m.get(&instrument_id).cloned().map_or(Lookup::Unknown, Lookup::Known),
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
pub struct LineBook(Mutex<HashMap<i64, &'static str>>);

impl LineBook {
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn refuse(&self, instrument_id: i64, why: &'static str) {
        self.0.lock().unwrap().insert(instrument_id, why);
    }

    fn reason(&self, instrument_id: i64) -> Option<String> {
        self.0.lock().unwrap().get(&instrument_id).map(|r| r.to_string())
    }
}

fn lines() -> Arc<LineBook> {
    static LINES: OnceLock<Arc<LineBook>> = OnceLock::new();
    LINES.get_or_init(Default::default).clone()
}

/// Why the running IBKR quote session has no line for `instrument_id`
/// (`Some("IBKR line limit")`), or `None` when it has one or never tried.
pub fn unsubscribed_reason(instrument_id: i64) -> Option<String> {
    lines().reason(instrument_id)
}

/// How a source finds a connected IBKR client.
pub type ClientFn = Arc<dyn Fn() -> Option<Arc<dyn TwsClient>> + Send + Sync>;

/// Any connected IBKR session: LIVE's, else PAPER's.
pub fn any_live_client() -> Option<Arc<dyn TwsClient>> {
    super::live_client(&super::connection_code("LIVE")).or_else(|| super::live_client(&super::connection_code("PAPER")))
}

fn process_client() -> ClientFn {
    Arc::new(any_live_client)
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
    /// (`bid == ask == 0`) while there is no two-sided book.
    fn quote(&self, instrument_id: i64) -> Option<Quote> {
        let (bid, ask, bid_size, ask_size) = match (self.bid, self.ask) {
            (Some(b), Some(a)) => (b, a, self.bid_size, self.ask_size),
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

/// IBKR live quotes for the held listings it has a contract for, on the
/// venues IBKR relays. One line per listing, at most [`IBKR_MAX_LINES`].
pub struct IbkrQuotes {
    client: ClientFn,
    listings: Arc<Listings>,
    lines: Arc<LineBook>,
}

impl IbkrQuotes {
    pub fn new(client: ClientFn, listings: Arc<Listings>, lines: Arc<LineBook>) -> Self {
        Self { client, listings, lines }
    }

    /// On the process-wide client, listings and line book.
    pub fn process_wide() -> Self {
        Self::new(process_client(), listings(), lines())
    }

    /// See [`unsubscribed_reason`]; this feed's own book.
    pub fn unsubscribed_reason(&self, instrument_id: i64) -> Option<String> {
        self.lines.reason(instrument_id)
    }

    /// Open a line for each of `wanted` (conId text → instrument id) not yet
    /// open, in instrument-id order, up to the cap; the rest are refused.
    async fn open(
        &self,
        client: &dyn TwsClient,
        wanted: impl IntoIterator<Item = (String, i64)>,
        open: &mut BTreeSet<i64>,
        streams: &mut SelectAll<BoxStream<'static, (i64, TwsTick)>>,
    ) -> Result<(), ProviderError> {
        let mut wanted: Vec<i64> = wanted.into_iter().map(|(_, id)| id).filter(|id| !open.contains(id)).collect();
        wanted.sort_unstable();
        wanted.dedup();
        for id in wanted {
            if open.len() >= IBKR_MAX_LINES {
                self.lines.refuse(id, LINE_LIMIT_REASON);
                continue;
            }
            let Lookup::Known(l) = self.listings.get(id) else { continue };
            match client.quote_stream(l.con_id, l.sec_type, &l.exchange).await {
                Ok(ticks) => {
                    open.insert(id);
                    streams.push(ticks.map(move |t| (id, t)).boxed());
                }
                Err(TwsError::NotConnected) => return Err(ProviderError::Request("IBKR gateway disconnected".into())),
                Err(e) => warn!(instrument = id, con_id = l.con_id, error = %e, "IBKR quotes: no line for this listing"),
            }
        }
        Ok(())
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
        if !i.venue.as_deref().is_some_and(exchanges::knows_mic) {
            return None;
        }
        match self.listings.get(i.id) {
            Lookup::Known(l) => Some(l.con_id.to_string()),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl LiveQuoteFeed for IbkrQuotes {
    async fn run_session(
        &self,
        symbols: HashMap<String, i64>,
        out: &mpsc::Sender<Quote>,
        add_rx: &mut mpsc::Receiver<SymbolAdds>,
        health: &dyn FeedHealth,
    ) -> Result<(), ProviderError> {
        let client = (self.client)().ok_or_else(|| ProviderError::Request("no IBKR gateway connected".into()))?;
        self.lines.clear();
        let mut open = BTreeSet::new();
        let mut streams = SelectAll::new();
        self.open(client.as_ref(), symbols, &mut open, &mut streams).await?;
        health.on_connected();
        info!(lines = open.len(), "IBKR quotes: live");

        let mut state: HashMap<i64, Line> = HashMap::new();
        let mut adds_open = true;
        let mut check = tokio::time::interval(CONNECTED_CHECK);
        loop {
            tokio::select! {
                adds = add_rx.recv(), if adds_open => match adds {
                    Some(adds) => self.open(client.as_ref(), adds, &mut open, &mut streams).await?,
                    // Driver gone; nothing more will be added, but keep streaming.
                    None => adds_open = false,
                },
                Some((id, tick)) = streams.next(), if !streams.is_empty() => {
                    health.on_check();
                    let line = state.entry(id).or_default();
                    if !line.apply(tick) {
                        continue;
                    }
                    let Some(quote) = line.quote(id) else { continue };
                    health.on_event();
                    if out.send(quote).await.is_err() {
                        warn!("IBKR quotes: mark router gone, ending session");
                        return Ok(());
                    }
                }
                _ = check.tick() => {
                    if !client.connected() {
                        return Err(ProviderError::Request("IBKR gateway disconnected".into()));
                    }
                    health.on_check();
                }
            }
        }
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
    last: HashMap<(i64, NaiveDate), Instant>,
}

impl Pacer {
    /// Admit a request for `key` at `now`, or say how long until one may go.
    pub(crate) fn admit(&mut self, key: (i64, NaiveDate), now: Instant) -> Result<(), Duration> {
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
        self.sent.push_back(now);
        self.last.insert(key, now);
        Ok(())
    }
}

/// Official closes from IBKR's daily bars (futures: settlement, see
/// [`super::client::close_kind`]).
pub struct IbkrCloses {
    client: ClientFn,
    listings: Arc<Listings>,
    pacer: Mutex<Pacer>,
}

impl IbkrCloses {
    pub fn new(client: ClientFn, listings: Arc<Listings>) -> Self {
        Self { client, listings, pacer: Mutex::default() }
    }

    /// On the process-wide client and listings.
    pub fn process_wide() -> Self {
        Self::new(process_client(), listings())
    }
}

#[async_trait::async_trait]
impl CloseSource for IbkrCloses {
    fn product(&self) -> &'static str {
        SOURCE_CODE
    }

    async fn close(&self, inst: &InstrumentRef, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, String> {
        if !inst.venue.as_deref().is_some_and(exchanges::knows_mic) {
            return Ok(None);
        }
        let l = match self.listings.get(inst.id) {
            Lookup::Known(l) => l,
            Lookup::Unknown => return Ok(None),
            Lookup::NotLoaded => return Err("IBKR listings not loaded yet".into()),
        };
        let client = (self.client)().ok_or("no IBKR gateway connected")?;
        if let Err(wait) = self.pacer.lock().unwrap().admit((l.con_id, session), Instant::now()) {
            return Err(format!("IBKR history pacing: next request in {}s", wait.as_secs().max(1)));
        }
        client.daily_close(l.con_id, l.sec_type, &l.exchange, session).await.map_err(|e| e.to_string())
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
    use crate::connectors::ibkr_tws::client::{FakeTws, SecType, TickField, TwsClient, TwsTick};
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

    /// A feed on `fake` that knows `listings`, with its own line book.
    fn rig(listings: Vec<(i64, IbkrListing)>) -> (Arc<FakeTws>, Arc<IbkrQuotes>, Arc<Listings>) {
        let fake = Arc::new(FakeTws::new());
        let dir = Arc::new(Listings::default());
        dir.replace(listings.into_iter().collect());
        let client = fake.clone();
        let feed = Arc::new(IbkrQuotes::new(Arc::new(move || Some(client.clone() as Arc<dyn TwsClient>)), dir.clone(), Arc::new(LineBook::default())));
        (fake, feed, dir)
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
    fn run_on_gateway(feed: Arc<IbkrQuotes>, held: Vec<InstrumentRef>) -> mpsc::Receiver<Quote> {
        let health = StreamHealthRegistry::new();
        let (md, quotes) = MarketDataGateway::new(health.clone());
        md.handle().subscribe("held", held);
        let mut session = md.session(feed, health.handle("IBKR_TWS", "QUOTES", StreamKind::Feed));
        tokio::spawn(async move {
            let _md = md;
            session.run_once().await
        });
        quotes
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
        assert!(p.admit((1, day(23)), t0).is_ok());
        assert!(p.admit((1, day(23)), t0 + Duration::from_secs(5)).is_err());
        assert!(p.admit((2, day(23)), t0 + Duration::from_secs(5)).is_ok(), "another contract may go");
        assert!(p.admit((1, day(23)), t0 + Duration::from_secs(16)).is_ok());
        // The window slides: after 10 minutes the oldest requests no longer count.
        let mut p = Pacer::default();
        for i in 0..HISTORY_MAX_REQUESTS as i64 {
            p.admit((i, day(23)), t0).unwrap();
        }
        assert!(p.admit((999, day(23)), t0 + Duration::from_secs(60)).is_err());
        assert!(p.admit((999, day(23)), t0 + Duration::from_secs(601)).is_ok());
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
