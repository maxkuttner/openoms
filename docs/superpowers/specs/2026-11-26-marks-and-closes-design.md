# Marks and closes (market data, project 1)

## Intent

Positions and portfolios must be valued at a correct, explainable price. This is
the first of the market-data projects (agreed order: 1. marks and closes, 2. chart
store + chart and order book in Trade). It is the valuation-critical part: small,
solid, shipped first. The chart history is a cache built later on top.

## Principles (decided with the user)

- **A price belongs to its venue.** A listing (`symbol@venue`, e.g. `ESZ6@XCME`,
  `BTCUSDT@BINANCE`) is priced only from data of that venue. Another exchange's
  price is never used, not even as a fallback ("an exchange carries a price and
  that's it").
- **Data products per venue.** Sources are what providers sell per venue: IBKR's
  CME subscription, Databento `GLBX.MDP3`, Binance's public feed. Several products
  that relay the *same* venue form a priority list: first working one wins, next
  takes over when it is down or stale. A crypto exchange has exactly one product:
  its own feed.
- **US consolidated.** NYSE/NASDAQ listings are priced from consolidated-market
  relays (IBKR, Databento consolidated, Alpaca SIP). Single-exchange data (Alpaca
  IEX, an exchange's own feed) is a different market: shown, never used.
- **Mark = mid**, with fallbacks (below). Every value says which source and which
  step produced it.

## Goals

1. **Per-venue source policy** replacing `provider_feed_policy` (ranked by
   instrument class). Table keyed by venue (MIC code as in `instrument.venue`) and
   product; ordered; enabled flag. Drives `mark_router`.
2. **Mark resolution** per held listing, in order:
   1. mid of the best-ranked product with a fresh two-sided quote (fresh = received
      within 60 s while the venue is open per its calendar);
   2. last trade from that product if no two-sided quote;
   3. the last official close (below).
   No result → **no price** (never zero, never another venue).
   Each mark carries: price, step (`mid` | `last` | `close`), product, delayed flag,
   as-of time.
3. **Official closes store**: `daily_close(instrument_id, session_date, price,
   kind, source, fetched_at)`; kind `settlement` (futures), `official_close`
   (stocks, options), `utc_close` (crypto, the 00:00 UTC daily candle). Fetched
   once per session close per held listing, from the venue calendar's close time;
   retried on failure; kept indefinitely.
4. **Day P&L** reads the previous session's close from `daily_close` instead of the
   5-minute `daily_stats_poller`; the poller and `DailyStatsStore` are removed.
5. **IBKR live quotes**: IBKR TWS becomes a live quote product for the venues it
   relays (stocks, CME, Eurex, OPRA, …) using the existing TWS connection
   (`reqMktData` streaming; delayed data when the account has no subscription,
   labelled delayed). Today stocks and futures have no live mark at all.
6. **Data feeds board** (admin → Connectivity → Data feeds): the design on the
   "OpenOMS UI Redesign" canvas, artboard *Admin · Data sources*: one row per
   venue the user holds or trades, chips = products in priority order (drag),
   status per chip (live, delayed, not subscribed, not set up, different market,
   off), coverage, "no price: set up a source" gaps, change preview + Save, and
   "Check an instrument" (which product prices it, backups, why others are
   skipped). A broker connection's own products appear without extra setup.
7. **Positions / Portfolios** show per value its source and age (e.g.
   "IBKR · CME · delayed 15 min · 12 s"), and totals say "3 of 42 positions without
   a price" instead of silently assuming a value.

## Non-goals

- Stored candle history, the chart, the order book (project 2).
- Marks for listings nobody holds (only held listings are subscribed, as today;
  open orders and watchlists can be added in project 2).
- Persisting every mark (approach B rejected), a separate market-data service
  (approach C rejected), Kafka publishing of marks (can be added later).
- Theoretical/model prices for options with no quote.
- Bid/ask-side valuation for risk views.

## Anti-goals

- Valuing a listing at another venue's price.
- A stale price shown as if current, or a missing price shown as a number.
- Polling the providers every few minutes for data the OMS could fetch once.

## Constraints and current state

- `src/market_data.rs` keeps the gateway subscribed to held instruments.
- `gateway::md` runs feed sessions; crypto exchange feeds already cover only their
  own venue (`FeedSymbology::candidates` filters `venue`); Databento OPRA feed for
  options (`gateway::md::opra`).
- `src/mark_router.rs` ranks sources by `provider_feed_policy(source_code,
  instrument_class, rank)` with 10 s staleness failover → re-key by venue.
- `src/marks.rs` `MarkStore` (bid, ask, ts per instrument) → extend with step,
  source, delayed.
- `src/daily_stats_poller.rs` + `gateway::md::daily_stats` poll previous close
  every 5 min (user-flagged design debt) → replaced by `daily_close`.
- Venue calendars exist (`calendar` with timezone, `close_time`).
- IBKR TWS client (`crates/gateway/src/connectors/ibkr_tws/client.rs`) already
  uses `market_data(...).snapshot_once` for previous close; no streaming quotes.
- Positions valuation in `src/handlers.rs` (`load_positions`) via
  `positions::value(class, …)`.
- Stream health (live/connecting/down/stopped) exists and is the status source for
  board chips.
- Cockpit: shadcn/ui only; Data feeds page is `clients/web/src/pages/admin/DataFeeds.tsx`.
- Single user, pre-release: no compat shims; drop old tables.

## Approaches

- **A. Build on the existing pipeline (chosen).** Per-venue policy table + mark
  resolution in `mark_router`/`MarkStore` + `daily_close` table + IBKR quote feed +
  board UI. Smallest change, reuses tested pieces.
- B. A plus persisting every mark: survives restarts, mark history; costs a write
  per quote. Rejected: the close fallback covers restarts.
- C. Separate market-data service over Kafka. Rejected: doubles deployment for one
  user on one server.

## Calls made by Claude (user may correct)

- Freshness 60 s while the venue is open; delayed data counts as fresh if it keeps
  arriving, labelled delayed.
- Crypto close = 00:00 UTC daily candle.
- Missing prices are excluded from totals with a visible count.
- Venue = MIC code already used by `instrument.venue`.
- Products a connection offers are auto-registered for its venues; the user only
  orders/enables them.

## Decisions from the builder check (Claude's calls unless marked)

1. **Close sources reuse the per-venue product list.** A product declares what it
   can deliver (quotes, closes); closes are fetched from the first enabled product
   of the venue that offers them, falling back down the list. Product close
   fetchers: IBKR historical daily bar (settlement for futures), Databento daily
   OHLCV / settlement statistics, crypto exchange REST daily kline (00:00 UTC).
2. **Backfill.** On first hold, and at boot for every held listing missing it, the
   previous session's close is fetched immediately; Day P&L is never blank because
   `daily_close` starts empty.
3. **Two thresholds.** Product-to-product failover inside a venue stays at 10 s of
   silence (as `mark_router` today). The 60 s freshness decides only the ladder
   step: a best-product quote older than 60 s while the venue is open drops to
   `last`, then `close`.
4. **Close as mark.** A close is a valid price (normal on weekends and after
   hours), counted as priced and always labelled with its date ("close 2026-11-21").
   Older than 5 sessions of the venue's calendar → no price.
5. **Design reference.** The board's artboard is copied into the repo:
   `docs/superpowers/specs/cockpit-redesign-canvas/AdminDataFeeds.dc.html`
   (HTML mock with sample data; product names in it are placeholders to verify).
6. **Venue rows.** One row per `instrument.venue` code (MICs like XNYS/XNAS/XCME,
   and the crypto codes BINANCE/COINBASE/…). A product relaying several venues
   (IBKR US consolidated) appears on each of those rows, ordered per row.
7. **Delayed data.** Delayed bid/ask → `mid` step, labelled delayed; delayed last
   only → `last`. The delayed flag comes from the market-data type IBKR reports for
   the line (requested type and `marketDataType` callback), not from a guess.
8. **Migration.** `provider_feed_policy` is dropped. Products are re-registered from
   the configured connections and feeds: the venue's own feed first, then broker
   relays, then vendors. The `/admin/feeds` API and `src/feeds.rs` are replaced by
   the per-venue policy API the board uses.

## Left to the builder

Exact table/column names, how products are identified (connection code + product
code), migration from `provider_feed_policy`, UI component split, the IBKR
subscription/line limits handling (IBKR caps simultaneous market-data lines),
and how "different market" products are detected (configuration flag per
product, e.g. Alpaca feed = iex).
