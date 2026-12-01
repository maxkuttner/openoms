# Chart, order book and trades in Trade (market data, project 2)

## Intent

Trade already shows a chart (Lightweight Charts: candles, volume, MA, a depth view)
and an order book, but both run on made-up data (`sampleMarketData` in
`clients/web/src/marketData.ts`, with a "Sample data" badge). This project makes
them real.

The user wants the screen to **work like Hyperliquid's trade screen**: a quick
glance before placing an order plus some analysis, and nothing beyond what Binance
or Hyperliquid offer. It must work for **every listing traded on an exchange**,
not only crypto: what differs per source is how much data it has, not whether the
screen works.

This is project 2 of the agreed market-data order (1. marks and closes, shipped
v0.20; data plans, v0.25). Project 1's rules carry over unchanged (see
`2026-11-26-marks-and-closes-design.md`): **a price belongs to its venue**; a
listing's data comes only from products that relay its own venue, in the order
set on the Data feeds board; a different-market product (e.g. Alpaca IEX) is
never used.

## Goals

1. **Chart like Hyperliquid's** (Lightweight Charts, chosen by the user over
   TradingView Advanced Charts, whose licence does not fit a public repo):
   - bar sizes 1m, 3m, 5m, 15m, 30m, 1h, 2h, 4h, 8h, 12h, 1D, 3D, 1W, 1M (a few
     favourites as tabs, the rest in a menu); nothing below 1m;
   - candles + volume; indicators MA, EMA, VWAP (computed in the browser);
   - the last bar moves live;
   - the user's open orders on this listing as price lines (side, qty, price) and
     the position's average entry as a line;
   - scrolling back loads older bars;
   - the bar tooltip says where the bar came from (the venue's bar, or built by
     the OMS from trades) and the source product.
2. **Order book tab**: up to 20 levels per side, cumulative depth bars, spread
   row (absolute and %), price grouping (multiples of the tick size), size shown
   in base or quote. Redraws at most about twice a second.
3. **Trades tab**: the live tape of recent fills (price, size, time, aggressor
   side coloured when the source says it), newest first, the last 50 or so.
4. **Honest when a source has less**: a source that sends only best bid/ask shows
   one level, labelled "top of book only"; no trade stream → the Trades tab says
   why; no bar history → the chart says so; delayed data is labelled delayed
   (data plans' entitlement applies); no source → "no market data for this
   listing: set up a source" linking to Data feeds. Never another venue's data.
5. **Candle store** (tiers agreed during project 1, adjusted to fetch on demand):

   | Data | From | Kept |
   |---|---|---|
   | Trades | live stream | not stored |
   | Book | live stream | not stored |
   | 1m bars | the listing's source (fetched on demand) + the live stream | 30 days |
   | 1h bars | the listing's source (fetched on demand) | 1 year |
   | 1D bars | the venue's daily bar | indefinitely |

   Other sizes are derived: 3m/5m/15m/30m from 1m; 2h/4h/8h/12h from 1h;
   3D/1W/1M from 1D. Sizes therefore never disagree. Bars older than retention are
   fetched again when scrolled to (and may be stored again until pruned).
6. **Fetch on demand** (approach A, chosen by the user): opening a listing at a
   bar size loads what the store has and fetches only the missing range from the
   listing's best-ranked product that offers history; the live candle is built
   from the stream and merged with stored bars.
7. **Sources declare what they offer**, per product: bar history (which sizes,
   how far back), live trades, book depth (levels). The screen adapts to that.
   First wave: **Binance** (klines, trade stream, depth stream: full),
   **IBKR** (historical bars within its pacing, top of book from the existing
   quote lines, trades where its tick-by-tick limits allow, depth only with a
   depth subscription), **Databento** where a feed exists (OPRA today).
   **Alpaca** stays out until SIP exists (IEX is a different market).
8. **What gets live data**: the listing open in Trade, while it is open, plus
   held listings (as today), listings with open orders, and the user's watchlist
   (`watchlist_item`, per principal).

## Non-goals

- Drawing tools, an indicator library beyond MA/EMA/VWAP, multi-chart layouts.
- Sub-minute bars (1s etc.). Can be added later as an in-memory tier.
- Storing ticks or book snapshots; replay.
- Dragging order lines to amend orders (a later step; the lines are display only).
- Building Alpaca SIP or new Databento feeds (they arrive separately; when they
  do, they declare their capabilities and plug in).
- Changing marks, closes, or pricing rules.

## Anti-goals

- A chart, book or tape built from another venue's data, or from a
  different-market product.
- Data shown without saying when it is delayed, partial (top of book only) or
  sample.
- History fetching that trips a provider's pacing or rate limits (IBKR pacing
  violations, Binance weight bans), or that refetches what the store already has.
- Live subscriptions that pile up: a listing nobody views, holds, has an order
  in, or watches must be released (IBKR has a hard line cap).

## Constraints and current state

- **Browser side**: `MarketDataSource` (`marketData.ts`) is the seam
  (`candles`, `book`, `ticker`, `subscribe`); `PriceChart.tsx`, `OrderBook.tsx`
  consume it. Trade's layout already places chart left, book right.
  UI standard: shadcn/ui + app theme; charts Lightweight Charts; book a shadcn
  Table.
- **Push to the browser**: `src/live_updates.rs` runs one WebSocket per screen
  that sends **notices only** (the client refetches via REST), conflated (marks at
  most 1/s). Book and trades at ~2/s need data frames, not notices. Market data
  carries no account information, so sending it over the socket does not weaken
  the permission model, provided a socket receives only listings its principal
  may view.
- **Subscriptions**: `MdHandle` (`crates/gateway/src/md/mod.rs`) tracks owners per
  instrument; the union drives feed sessions. Today feeds **cannot unsubscribe
  mid-session** (an unwanted listing stays until the next reconnect). Viewing a
  listing in Trade makes subscriptions come and go, so unsubscribe must work at
  least for IBKR (hard cap: `IBKR_MAX_LINES` = 90 quote lines).
- **Existing history fetches** (one daily bar each, for closes): Binance klines
  (`connectors/binance/adapter.rs`), IBKR `historical_data` with a pacing limiter
  (`ibkr_tws/client.rs`, `feed.rs`), Databento `ohlcv-1d` (`md/opra.rs`). They are
  the starting points for bar history.
- **Quotes today** are top of book only (`dataprovider::Quote`, bid/ask/last);
  the mark router consumes them. Depth and trades are new streams.
- **Entitlement** (data plans): per connection/product/venue level; delayed data
  must be labelled delayed, `none` means no data.
- Single user, pre-release: no compat shims. Postgres via sqlx; migrations in
  `db/migrations/ods/oms/`.

## Approaches (for the candle history)

- **A. Fetch on demand and store (chosen).** First view fetches from the source
  and stores; later views fetch only the gap; live candle from the stream. Fast on
  reopen, survives IBKR's pacing, history grows where the user looks. Most code:
  gap filling, merging live and stored bars.
- B. Record continuously from live streams. Simple reads, but gaps while the OMS is
  down and no history before subscribing; ends up needing A's fetching anyway.
- C. Never store; ask the provider on every view. Least code, but IBKR pacing makes
  switching sizes slow or refused, and repeated loads waste rate budget.

Chart library: **Lightweight Charts** (chosen) over TradingView Advanced Charts
(licence per install; files cannot live in the public repo).

## Design (decided parts)

**Bars.** A stored bar: listing, size (`1m`/`1h`/`1d`), open time (UTC), OHLC,
volume, origin (`venue` | `built`), source product, fetched/updated time.
1D bars align to the venue's session (as daily closes do); 1m/1h to UTC.
Derived sizes are computed from the stored tier on read, aligned to UTC (1D-based
ones to sessions). A live candle replaces the stored bar of the same time once
the period closes and the source's own bar is available (venue beats built).

**History requests.** `bars(listing, size, from, to)` returns stored bars and
fills gaps from the best-ranked product (Data feeds order) that offers history
for that size; a product that cannot (no history, not entitled) is skipped,
never another venue. Fetches go through each provider's existing rate limiter;
concurrent requests for the same range share one fetch.

**Live data.** Per listing, a hub fans out the source's trades and book (or top
of book) to whoever watches. The browser subscribes per listing over the existing
cockpit WebSocket and receives data frames (book snapshot ≤ 2/s, trades batched,
current candle), plus the existing notices. Closing the listing or the screen
releases the subscription (a short grace period avoids churn when flipping
between listings).

**Owners.** Live data is owned by: Trade views (per open socket and listing),
held set (existing), open orders, watchlist. When no owner remains the feed
unsubscribes.

**Capabilities.** Each product declares what it offers (bar sizes and history
depth, trades yes/no, book levels); the browser gets them with the listing's data
status so it can label "top of book only", "no trades from this source", etc.

**Screen.** Chart left; right column Order Book | Trades tabs above the order
ticket; the existing Orders / Positions tabs below the chart. The depth view and
the Sample data path are removed once real data flows (the sample source may stay
for tests).

## Decided by the user

- Hyperliquid's screen is the model; Lightweight Charts; candle history approach A.
- **Header change %** is measured against the **previous session close**, the
  same reference as Day P&L (stocks/futures: previous session's official close or
  settlement; crypto: 00:00 UTC close), labelled "vs prev close", not "24h".
  (Claude's call on top: a listing viewed or watched but not held gets its
  previous close through the existing closes backfill into `daily_close`, so the
  header never needs a separate reference.)

## Decided (Claude's calls; the user may correct)

- Bar sizes and tiers as in Goals 1 and 5; retention 30 days (1m), 1 year (1h),
  indefinite (1D).
- Indicators MA, EMA, VWAP; VWAP resets per session (per UTC day for crypto).
- Book: 20 levels per side, ≤ 2 redraws/s, grouping by tick multiples.
- Trades tab: last 50 fills, not stored.
- Order lines display only; position line = average entry.
- Grace period before releasing a viewed listing: 30 s.
- 1D bars come from the venue's daily bar; official closes (`daily_close`) stay
  the authority for P&L and are not replaced by chart bars.
- **Line priority when a feed's line cap is full** (IBKR 90 quote lines, fewer
  for depth/tick-by-tick): held > open orders > viewed in Trade > watchlist. A
  higher owner takes a line from the lowest one; the bumped listing shows "line
  limit reached" (the existing `LINE_LIMIT_REASON`). Marks never lose a line to
  the chart.
- **Who may receive market data on the socket**: any signed-in principal, for any
  listing. Market data holds no account information; orders and positions keep
  their existing portfolio scoping. No new permission.
- **Watchlist owners**: only watchlists of principals with an open cockpit socket
  (released when the last socket closes, after the grace period). Nobody looking
  → no watchlist lines.
- **Bars without a trade stream** (e.g. IBKR top of book): the live candle is
  built from `last` updates (volume from last size where the source sends it,
  else none); such built bars are shown live but not stored. Only venue bars, and
  bars built from a real trade stream, are stored.
- **Mixed products**: a gap the best-ranked product cannot fill falls through to
  the next product for the same venue. Each stored bar keeps its product (shown
  in the tooltip); the store key is (listing, size, open time), so a later
  ranking change does not invalidate stored bars. Venue bars replace built ones.
- **Instrument header** (last, change, bid/ask) becomes real in this project
  from the mark and the quote stream; the Sample data path is removed from Trade.

## Left to the builder

- Table layout, partitioning and pruning job for the candle store.
- Exact WebSocket frame shapes and how the cockpit socket carries data frames
  next to notices (or a second socket, if cleaner).
- How each feed adds trades and depth streams, and unsubscribe per feed (IBKR
  `cancelMktData`, Binance stream unsubscribe).
- IBKR: bar sizes/durations per request within pacing; tick-by-tick trade limits;
  whether depth is offered when the account has a depth subscription.
- Databento: which schemas serve bars and trades for OPRA now (`ohlcv-1m`,
  `trades`) and later datasets.
- How far back the first fetch goes per size (enough to fill a screen: about 300
  to 1,000 bars).
