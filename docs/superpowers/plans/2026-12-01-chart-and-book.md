# Chart, Order Book and Trades Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace Trade's sample chart, book and header with real per-venue market data: a Hyperliquid-style chart (stored, fetched-on-demand candles), a live order book and a trades tape, for every exchange-listed instrument.

**Architecture:** The gateway crate gains pure bar types and aggregation (`md/bars.rs`), a `BarSource` registry next to `CloseSources`, and a live per-listing hub for trades and book (`md/live.rs`) fed by the existing feed sessions. The binary stores bars in a new `oms.market_bar` table, serves `GET /market/bars` (store + gap fill through the venue's ranked products), and streams book/trades/candle frames over a new per-listing WebSocket `GET /market/stream`. Subscriptions carry an owner priority so IBKR's capped lines go to held > orders > viewed > watchlist, and feeds can now unsubscribe mid-session.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, reqwest, ibapi), React + TS with shadcn/ui, Lightweight Charts (already a dependency).

**Spec:** `docs/superpowers/specs/2026-12-01-chart-and-book-design.md`

## Global Constraints

- A price belongs to its venue: chart, book, tape and header for a listing come only from products relaying that listing's venue, in Data feeds order (`VenuePolicy::rank`/`order`); disabled and different-market products are never used.
- Bar sizes: `1m, 3m, 5m, 15m, 30m, 1h, 2h, 4h, 8h, 12h, 1D, 3D, 1W, 1M`; nothing below 1m. Favourite tabs: `1m 5m 15m 1h 4h 1D`; the rest in a menu.
- Stored tiers: `1m` kept 30 days, `1h` kept 1 year, `1d` kept indefinitely. Derived: 3m/5m/15m/30m from 1m; 2h/4h/8h/12h from 1h; 3D/1W/1M from 1D.
- Store key (listing, size, open time). Bar origin `venue` | `built`; a venue bar replaces a built one, never the reverse. Each bar keeps its product.
- 1m/1h align to UTC; 1D to the venue's session date (as `daily_close`); 1W starts Monday, 1M on the 1st, 3D counts from 1970-01-01 (Unix epoch days / 3).
- Built bars from a real trade stream are stored; bars built from `last` updates (no trade stream) are shown live, never stored.
- Book: up to 20 levels per side, at most 2 frames/s per socket; grouping by tick-size multiples (browser side).
- Trades tab: last 50 fills, not stored.
- Line priority when a feed's cap is full: `Held(0) > Orders(1) > Viewed(2) > Watchlist(3)`; the bumped listing gets reason `LINE_LIMIT_REASON` ("IBKR line limit").
- Viewed listing released 30 s after its last viewer socket closes; watchlist lines only while the principal has an open market socket.
- Market data sockets: any signed-in principal, any listing; same upgrade/credential checks as `/updates`.
- Header change % vs previous session close (same `prev_close` as Day P&L, from `/marks`), labelled "vs prev close". Viewed or watched listings get their closes via `closes::backfill`.
- Indicators MA(20), EMA(20), VWAP (resets per venue session; per UTC day for 24/7 venues), computed in the browser.
- Honest labels (exact copy): "top of book only", "No trades from this source", "No bar history from this source", "Delayed", "No market data for this listing: set up a source" (links to Data feeds).
- Order lines display only; position line = average entry price.
- `daily_close` stays the authority for P&L; chart bars never replace it.
- Cockpit UI: shadcn/ui + app theme, charts Lightweight Charts, book a shadcn Table. Single user, pre-release: no compat shims.
- Tests: never the `.env` database; ignored DB tests only on a throwaway Postgres; always `--skip real_docker` with `--ignored`.
- Public repo: no references to the user's servers.

## Review Focus

1. A listing whose ranked products offer no history (e.g. only a quote relay): chart shows "No bar history from this source", the book/tape still work, no error loop of fetches. → Task 5 `no_product_with_history_returns_empty_with_reason`.
2. Switching listings or bar sizes quickly (user flips through a watchlist): concurrent requests for the same range share one provider fetch and IBKR pacing is never exceeded. → Task 5 `concurrent_requests_share_one_fetch`.
3. The IBKR cap is full of held listings and the user opens a new listing: held marks keep their lines; the viewed listing shows "IBKR line limit". Held always beats viewed, and a view never bumps a held line. → Task 7 `viewed_never_bumps_held`.
4. Socket drops and reconnects within 30 s (tab sleep, network blip): no unsubscribe/resubscribe churn at the provider. → Task 9 `reconnect_within_grace_keeps_subscription`.
5. A bar period straddling a restart or a gap fetch (live built bar exists, venue bar arrives later): venue bar replaces the built one; a later built bar never overwrites a venue bar. → Task 2 `venue_bar_beats_built`.

---

### Task 1: Bar types and aggregation (pure)

**Files:**
- Create: `crates/gateway/src/md/bars.rs`
- Modify: `crates/gateway/src/md/mod.rs` (add `pub mod bars;`)

**Interfaces:**
- Produces:
  - `pub enum BarSize { M1, M3, M5, M15, M30, H1, H2, H4, H8, H12, D1, D3, W1, Mo1 }` with `fn parse(s: &str) -> Option<Self>` / `fn as_str(&self) -> &'static str` (`"1m".."1M"` exactly as in Global Constraints) and `fn tier(&self) -> BarTier`.
  - `pub enum BarTier { M1, H1, D1 }` (the stored tiers; `as_str` `"1m" | "1h" | "1d"`).
  - `pub enum BarOrigin { Venue, Built }` (`as_str` `"venue" | "built"`).
  - `pub struct Bar { pub open_time: DateTime<Utc>, pub open: f64, pub high: f64, pub low: f64, pub close: f64, pub volume: Option<f64>, pub origin: BarOrigin, pub product: String }`.
  - `pub fn bucket_start(size: BarSize, t: DateTime<Utc>) -> DateTime<Utc>` (UTC sizes) and `pub fn day_bucket_start(size: BarSize, session: NaiveDate) -> NaiveDate` (D1/D3/W1/Mo1 on session dates).
  - `pub fn aggregate(size: BarSize, tier_bars: &[Bar]) -> Vec<Bar>` (input sorted by open_time, from `size.tier()`; output OHLC = first open, max high, min low, last close; volume = sum, `None` if any input `None`; origin `Built` if any input built; product of the last input).

- [ ] **Step 1: Write failing tests** in `bars.rs`: `parse_round_trips_every_size` (all 14 strings), `tiers_follow_the_spec` (`M15.tier()==M1`, `H4.tier()==H1`, `W1.tier()==D1`), `four_hour_buckets_align_to_utc` (`bucket_start(H4, 2026-12-01T05:30Z) == 04:00Z`), `week_starts_monday` (`day_bucket_start(W1, 2026-12-03) == 2026-11-30`), `three_day_counts_from_epoch` (`day_bucket_start(D3, 1970-01-04) == 1970-01-04`, `1970-01-06 → 1970-01-04`), `aggregate_ohlcv` (three 1m bars → one 3m: open of first, max/min, last close, summed volume), `missing_volume_stays_none`.
- [ ] **Step 2:** `cargo test -p gateway md::bars` → FAIL (module missing).
- [ ] **Step 3:** Implement `bars.rs`.
- [ ] **Step 4:** `cargo test -p gateway md::bars` → PASS.
- [ ] **Step 5:** Commit `feat(gateway): bar sizes, buckets and aggregation`.

### Task 2: Bar store

**Files:**
- Create: `db/migrations/ods/oms/0084_MARKET_BAR.sql`, `src/bar_store.rs`
- Modify: `src/main.rs` (module, prune task), `src/setup/database/assets.rs` (bump the `oms migrations` count assertion from 84 to 85)

**Interfaces:**
- Consumes: Task 1 `Bar`, `BarTier`, `BarOrigin`.
- Produces:
  - Table `oms.market_bar(instrument_id BIGINT REFERENCES instrument(id) ON DELETE CASCADE, tier TEXT CHECK (tier IN ('1m','1h','1d')), open_time TIMESTAMPTZ, open/high/low/close DOUBLE PRECISION NOT NULL, volume DOUBLE PRECISION NULL, origin TEXT CHECK (origin IN ('venue','built')), product TEXT NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (instrument_id, tier, open_time))`. 1d bars store the session date at 00:00 UTC.
  - `pub async fn upsert(pool: &PgPool, instrument_id: i64, tier: BarTier, bars: &[Bar]) -> Result<u64, sqlx::Error>`: insert or update, except a `built` row never overwrites a `venue` row (`ON CONFLICT … DO UPDATE … WHERE market_bar.origin = 'built' OR EXCLUDED.origin = 'venue'`).
  - `pub async fn range(pool: &PgPool, instrument_id: i64, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, sqlx::Error>` (sorted ascending, `[from, to)`).
  - `pub async fn prune(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error>`: delete `1m` older than 30 days, `1h` older than 365 days; `1d` never.
  - `pub fn run_prune(pool: PgPool)` spawned in `main.rs`, hourly.

- [ ] **Step 1: Write failing ignored DB tests** in `bar_store.rs` (isolated pool pattern as in `src/venue_sources.rs` tests): `upsert_then_range_round_trips`, `venue_bar_beats_built` (venue then built for the same key → venue kept; built then venue → venue), `prune_keeps_tiers_per_retention` (1m at now−31d gone, 1m at now−29d kept, 1h at now−366d gone, 1d at now−3000d kept), `instrument_delete_cascades`.
- [ ] **Step 2:** Run on a throwaway DB: `cargo test --bin oms bar_store -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Write the migration and `bar_store.rs`; bump the count.
- [ ] **Step 4:** Same command → PASS. `cargo build` clean.
- [ ] **Step 5:** Commit `feat: market_bar store with tiered retention`.

### Task 3: Product capabilities, BarSource registry, Binance bars

**Files:**
- Modify: `crates/gateway/src/md/products.rs` (`Product`), `crates/gateway/src/md/bars.rs` (trait + registry), `crates/gateway/src/connectors/mod.rs` (`Connector::public_bars`), `crates/gateway/src/connectors/binance/adapter.rs` + `mod.rs`, `src/main.rs` (register like `public_closes` at 1700-1705), `src/app_state.rs` (`bar_sources()`)
- Test: in the same files; fixture `crates/gateway/src/connectors/binance/testdata/klines_1m.json`

**Interfaces:**
- Produces:
  - On `Product`: `pub bars: &'static [BarTier]` (empty = no history), `pub trades: bool`, `pub depth: u8` (levels; `1` = top of book, `0` = none). Set for every existing product: BINANCE `[M1,H1,D1]`, trades, 20; BYBIT/OKX/COINBASE: `[]`, false, 1 (unchanged scope); IBKR_TWS `[M1,H1,D1]`, trades, 1; DATABENTO (OPRA) `[M1,H1,D1]`, trades, 1; all listed-only/different-market products `[]`, false, 0.
  - `#[async_trait] pub trait BarSource: Send + Sync { fn product(&self) -> &'static str; async fn bars(&self, inst: &InstrumentRef, tier: BarTier, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>, String>; }` (venue bars, origin `Venue`, product = `self.product()`; for `D1` `open_time` is the session date at 00:00 UTC).
  - `pub struct BarSources` with `new/set/remove/get(product)` exactly like `CloseSources`.
  - `Connector::public_bars(&self) -> Option<Arc<dyn BarSource>> { None }`; Binance returns one using `/api/v3/klines?symbol=..&interval=1m|1h|1d&startTime=..&endTime=..&limit=1000`, paging until `to`, via `closes::get_json` (rate-limit retry already there).

- [ ] **Step 1: Write failing tests**: `products_declare_capabilities` (BINANCE bars has `H1`, depth 20; ALPACA products depth 0), `binance_klines_url_pages` (url for 1h from/to; second page starts after the last open time), `binance_klines_decode` (fixture → bars with origin Venue, product "BINANCE", volume Some).
- [ ] **Step 2:** `cargo test -p gateway` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p gateway` → PASS; `cargo build` clean.
- [ ] **Step 5:** Commit `feat(gateway): bar sources and Binance klines history`.

### Task 4: IBKR and Databento bar sources

**Files:**
- Modify: `crates/gateway/src/connectors/ibkr_tws/client.rs` (bars request, near `historical_data` at ~910), `crates/gateway/src/connectors/ibkr_tws/feed.rs` (reuse the history pacing limiter: `HISTORY_MAX_REQUESTS` = 60 per `HISTORY_WINDOW` 600 s, `HISTORY_IDENTICAL_GAP` 15 s), `crates/gateway/src/md/opra.rs` (Databento), `src/main.rs` (register when the IBKR client / OPRA credential exists, where their close sources are registered)

**Interfaces:**
- Consumes: Task 3 `BarSource`, `BarSources`.
- Produces: `IbkrBars` (product `"IBKR_TWS"`) and `OpraBars` (product of the existing OPRA close source) implementing `BarSource`.
  - IBKR: `BarSize::OneMinute` for M1 (max duration per request 1 day), `OneHour` for H1 (≤ 1 month per request), `Day` for D1 (≤ 1 year); `WhatToShow::Trades` for stocks/futures, `Midpoint` when the class has no trades (FX); one request at a time through the limiter; never exceeds pacing (waits instead).
  - Databento: `schema=ohlcv-1m|ohlcv-1h|ohlcv-1d` on the historical endpoint already used for closes.

- [ ] **Step 1: Write failing tests**: `ibkr_bar_requests_split_by_max_duration` (M1 for 3 days → 3 requests), `ibkr_history_waits_for_pacing` (61st request inside the window waits; use the existing limiter's fake clock pattern), `opra_bars_use_ohlcv_schema` (url has `schema=ohlcv-1h`), `opra_bars_decode` (fixture `testdata/opra_ohlcv_1h.json`).
- [ ] **Step 2:** `cargo test -p gateway` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p gateway` → PASS.
- [ ] **Step 5:** Commit `feat(gateway): IBKR and Databento bar history`.

### Task 5: History service and `GET /market/bars`

**Files:**
- Create: `src/bars.rs`
- Modify: `src/main.rs` (route), `docs/openapi.json`

**Interfaces:**
- Consumes: Tasks 1–4; `VenuePolicy::order(venue)`; data plans `entitlement` (skip products whose level is `None`/`OtherMarket`).
- Produces:
  - `pub async fn bars(state: &AppState, instrument_id: i64, size: BarSize, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<BarsResult, BarsError>` where `pub struct BarsResult { pub bars: Vec<Bar>, pub note: Option<String> }`. Algorithm: read stored tier range; compute missing sub-ranges (gaps of whole tier buckets, ignoring periods the venue calendar says are closed, and never the still-open current bucket); for each gap ask ranked products in order that declare the tier and have a registered `BarSource`, falling through on `Err` or empty; upsert results; aggregate to `size`. No usable product → `note = Some("No bar history from this source")`.
  - Single-flight: concurrent calls for the same (instrument, tier, gap) await one fetch (`tokio::sync::Mutex` map or `futures::Shared`).
  - `GET /market/bars?instrument_id=&size=&to=&limit=` (default `limit` 500, max 1000; `to` default now) → `{ bars: [{t, o, h, l, c, v, origin, product}], note }`; `t` = Unix seconds.

- [ ] **Step 1: Write failing tests** (fake `BarSource`s, isolated DB): `stored_range_is_not_refetched` (second call → zero source calls), `gap_falls_through_to_next_product` (first ranked `Err` → second's bars stored with its product), `disabled_or_other_market_product_is_skipped`, `no_product_with_history_returns_empty_with_reason`, `concurrent_requests_share_one_fetch` (two tasks, one source call), `derived_sizes_aggregate_from_tier` (`15m` from 1m store), `closed_session_is_not_a_gap` (weekend for an XNYS listing → no fetch).
- [ ] **Step 2:** `cargo test --bin oms bars:: -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Implement `bars.rs` and the route.
- [ ] **Step 4:** Same → PASS; update `docs/openapi.json`.
- [ ] **Step 5:** Commit `feat: market bars service with gap fill across ranked products`.

### Task 6: Live trades and book in the gateway

**Files:**
- Create: `crates/gateway/src/md/live.rs`
- Modify: `crates/dataprovider/src/quote.rs` (event types), `crates/gateway/src/md/mod.rs` (hub on `MarketDataGateway`), `crates/gateway/src/md/session.rs` (pass hub to sessions), `crates/gateway/src/connectors/binance/feed.rs` (streams)

**Interfaces:**
- Produces:
  - In `dataprovider`: `pub struct Trade { pub instrument_id: i64, pub price: f64, pub size: f64, pub aggressor: Option<Side>, pub ts: DateTime<Utc>, pub source_code: &'static str }`; `pub struct BookSnapshot { pub instrument_id: i64, pub bids: Vec<(f64, f64)>, pub asks: Vec<(f64, f64)>, pub ts: DateTime<Utc>, pub source_code: &'static str, pub delayed: bool }`; `pub enum MarketEvent { Trade(Trade), Book(BookSnapshot) }`.
  - `run_session` gains `events: &LiveSink` (a cheap clonable sender; feeds that only quote ignore it).
  - `md::live::LiveHub`: `pub fn watch(&self, instrument_id: i64) -> broadcast::Receiver<MarketEvent>` (capacity 256; lagging receivers skip), `pub fn sink(&self) -> LiveSink`; keeps the latest `BookSnapshot` per listing for new watchers (`fn last_book(&self, id) -> Option<BookSnapshot>`).
  - Binance: per subscribed symbol also `<sym>@trade` and `<sym>@depth20@100ms`; `m` (buyer is maker) → aggressor `Sell`, else `Buy`.
  - Top-of-book-only sources: the hub derives a one-level `BookSnapshot` from each `Quote` (sizes from `bid_size/ask_size`) when the product's `depth == 1`.

- [ ] **Step 1: Write failing tests**: `decodes_a_trade_frame` and `decodes_a_depth20_frame` (fixtures in `binance/testdata`), `aggressor_from_maker_flag`, `hub_replays_last_book_to_new_watcher`, `quote_becomes_one_level_book_for_top_of_book_products`.
- [ ] **Step 2:** `cargo test -p gateway -p dataprovider` → FAIL.
- [ ] **Step 3:** Implement; update every `run_session` impl/fake to the new signature.
- [ ] **Step 4:** `cargo test -p gateway -p dataprovider` → PASS; `cargo build` clean.
- [ ] **Step 5:** Commit `feat(gateway): live trades and book hub, Binance trade and depth streams`.

### Task 7: Owner priority and mid-session unsubscribe

**Files:**
- Modify: `crates/gateway/src/md/mod.rs` (`Interests`, `MdHandle`), `crates/gateway/src/md/session.rs` (`watch_held` sends removals too), `crates/dataprovider/src/quote.rs` (`SymbolAdds` → `SymbolChanges`), `crates/gateway/src/connectors/ibkr_tws/feed.rs` (`open` at ~389, cancel lines), `crates/gateway/src/connectors/binance/feed.rs` (`UNSUBSCRIBE`), other feeds' `run_session` (accept removals; may ignore them), `src/market_data.rs`

**Interfaces:**
- Produces:
  - `pub enum Priority { Held = 0, Orders = 1, Viewed = 2, Watchlist = 3 }` (`Ord`, lower = more important).
  - `MdHandle::subscribe(&self, owner: &str, priority: Priority, instruments: Vec<InstrumentRef>)` (existing callers: held → `Held`, strategies → `Orders`); the watched map value becomes `(InstrumentRef, Priority)` = best priority among owners.
  - `pub struct SymbolChanges { pub added: HashMap<String, (i64, Priority)>, pub removed: Vec<i64> }` delivered through the existing add channel; `run_session`'s initial `symbols` become `HashMap<String, (i64, Priority)>`.
  - IBKR `open`: order wanted by (priority, id); at the cap, a wanted listing with a better priority cancels the open line with the worst priority (ties: highest id) and takes it; the cancelled listing is refused with `LINE_LIMIT_REASON`. Removed listings cancel their lines (`cancelMktData`).
  - `src/market_data.rs`: also subscribe open-order listings (owner `"orders"`, `Priority::Orders`; orders in a non-terminal state) on each order-lane event and the 60 s recheck.

- [ ] **Step 1: Write failing tests**: `best_priority_wins_across_owners` (held+watchlist → Held), `removal_reaches_the_session` (unsubscribe last owner → `removed` contains id), `ibkr_better_priority_takes_a_line_at_the_cap` (cap full of Watchlist, Held arrives → one watchlist line cancelled, refused with "IBKR line limit"), `viewed_never_bumps_held` (cap full of Held, Viewed arrives → refused, no cancel), `ibkr_cancels_removed_lines`, `binance_sends_unsubscribe`, `open_orders_are_subscribed` (DB, ignored).
- [ ] **Step 2:** `cargo test -p gateway` and `cargo test --bin oms market_data -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Implement; adapt existing tests (`a_strategy_interest_survives_the_held_set_dropping_it`, `an_unsubscribed_instrument_is_not_resubscribed_on_reconnect`) to the new signatures without weakening them.
- [ ] **Step 4:** Same commands → PASS; full `cargo test` green.
- [ ] **Step 5:** Commit `feat(md): owner priority, line preemption and mid-session unsubscribe`.

### Task 8: IBKR trades and the live bar builder

**Files:**
- Modify: `crates/gateway/src/connectors/ibkr_tws/client.rs` + `feed.rs` (tick-by-tick `AllLast` for Viewed listings only)
- Create: `src/live_bars.rs`; Modify: `src/main.rs`

**Interfaces:**
- Consumes: Task 6 `LiveHub`, `MarketEvent`; Task 2 `bar_store::upsert`; Task 1 `bucket_start`.
- Produces:
  - IBKR tick-by-tick trades: at most `IBKR_MAX_TICK_BY_TICK = 3` concurrent, only for listings whose best priority is `Viewed` or better *and* currently viewed (the hub reports watcher counts: `LiveHub::watchers(&self, id) -> usize`); beyond the cap the listing gets no trades (Trades tab says "No trades from this source").
  - `live_bars::LiveBars`: per watched listing, the current 1m bar. From `Trade` events → origin `Built`, volume = summed size, **stored** via `upsert` when the minute closes. Without trades, from `Quote.last` changes → origin `Built`, volume `None`, **not stored**. `pub fn current(&self, id: i64) -> Option<Bar>` and a `broadcast` of bar updates per listing.

- [ ] **Step 1: Write failing tests**: `ibkr_tick_by_tick_capped_at_three`, `trades_build_and_store_the_minute` (two trades in 10:00, one in 10:01 → stored 10:00 bar with OHLC/volume, origin built), `last_only_bars_are_never_stored`, `built_bar_does_not_replace_stored_venue_bar` (relies on Task 2 rule).
- [ ] **Step 2:** `cargo test -p gateway ibkr_tws` and `cargo test --bin oms live_bars -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same → PASS.
- [ ] **Step 5:** Commit `feat: IBKR trade ticks and live bar builder`.

### Task 9: Market stream socket

**Files:**
- Create: `src/market_stream.rs`
- Modify: `src/main.rs` (route `GET /market/stream`), `src/live_updates.rs` (make `upgrade_allowed`, `socket_credential`, credential recheck reusable; no behaviour change), `docs/openapi.json`

**Interfaces:**
- Consumes: Tasks 6–8; `closes::backfill`; `instruments_api` watchlist query; data plans entitlement (for `delayed` label).
- Produces:
  - `GET /market/stream?instrument_id=` (WebSocket). On open: subscribe owner `"view:<instrument_id>"` with `Priority::Viewed` (ref-counted across sockets), subscribe the principal's watchlist as owner `"watch:<principal_id>"` (`Priority::Watchlist`, ref-counted per principal), and run `closes::backfill` for the listing if it has no previous close.
  - First frame `{"type":"status","products":[{code,label,rank,bars,trades,depth,delayed}],"note":<string|null>}`; note "No market data for this listing: set up a source" when no ranked product covers it.
  - Then frames: `{"type":"book","bids":[[p,s]],"asks":[[p,s]],"top_only":bool,"delayed":bool,"ts"}` at most every 500 ms (latest wins), `{"type":"trades","items":[{p,s,side,t}]}` batched per 250 ms, `{"type":"bar","t","o","h","l","c","v","origin"}` on change (≤ 1/s).
  - Release: when the last socket for a listing closes, unsubscribe `"view:<id>"` after `VIEW_GRACE = 30 s` unless a socket reopened; same for the watchlist owner per principal.
  - Credential recheck every 15 s as `/updates` does; revoked → close with `AUTH_REVOKED_REASON`.

- [ ] **Step 1: Write failing tests** (unit-level with a fake hub and a paused tokio clock): `first_frame_is_status`, `book_frames_are_throttled_to_two_per_second`, `trades_are_batched`, `reconnect_within_grace_keeps_subscription` (close at t, reopen at t+10 s → no unsubscribe), `release_after_grace` (no reopen → unsubscribe at t+30 s), `no_source_note`, `watchlist_owner_tied_to_open_sockets`.
- [ ] **Step 2:** `cargo test --bin oms market_stream` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same → PASS; full `cargo test` green; `docs/openapi.json` updated.
- [ ] **Step 5:** Commit `feat: per-listing market data stream`.

### Task 10: Real market data source in the cockpit, book and trades

**Files:**
- Modify: `clients/web/src/marketData.ts` (interface becomes async/live; sample kept for tests only), `clients/web/src/components/market/OrderBook.tsx`, `clients/web/src/components/trading/InstrumentHeader.tsx`, `clients/web/src/pages/trading/Trade.tsx`
- Create: `clients/web/src/marketStream.ts`, `clients/web/src/components/market/TradesTape.tsx`, `clients/web/src/bookGrouping.ts`
- Test: `clients/web/src/marketStream.test.ts`, `clients/web/src/bookGrouping.test.ts`

**Interfaces:**
- Consumes: Task 5 `/market/bars`, Task 9 `/market/stream`, existing `/marks` (`prev_close`).
- Produces:
  - `marketStream.ts`: `openMarketStream(instrumentId: number, onFrame: (f: MarketFrame) => void): () => void` (reconnects with the same watchdog pattern as `api/liveUpdates.tsx`); `type MarketFrame` mirroring Task 9 frames; `useMarketStream(instrumentId)` → `{ status, book, trades (≤ 50, newest first), bar }`.
  - `fetchBars(instrumentId: number, size: string, to?: number, limit?: number): Promise<{bars: Candle[], note: string | null}>`.
  - `bookGrouping.ts`: `groupBook(book: Book, step: number, side: "base" | "quote"): GroupedBook` (bids floor to step, asks ceil to step, sizes summed, cumulative totals, `spread` and `spreadPct` from best levels); `groupSteps(tick: number): number[]` = `[1,2,5,10,50,100] × tick`.
  - `OrderBook`: grouping select, base/quote toggle, cumulative depth bars, spread row, labels "top of book only" / "Delayed".
  - Right column Tabs: "Order Book" | "Trades"; `TradesTape` shows price, size, time, side colour; empty → "No trades from this source".
  - `InstrumentHeader`: last/bid/ask from `/marks` + stream, change % vs `prev_close`, label "vs prev close"; no `SampleBadge` in Trade.
  - Trade passes numeric `instrument.id` (not symbol).

- [ ] **Step 1: Write failing tests**: `groups_bids_down_and_asks_up`, `cumulative_totals_and_spread`, `quote_side_multiplies_by_price`, `steps_are_tick_multiples`, `stream_keeps_last_50_trades_newest_first`, `status_note_surfaces`.
- [ ] **Step 2:** `cd clients/web && npm test` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `npm test` → PASS; `npx tsc --noEmit -p .` clean.
- [ ] **Step 5:** Commit `feat(web): live order book, trades tape and real header in Trade`.

### Task 11: Chart: sizes, history, indicators, order lines; docs

**Files:**
- Modify: `clients/web/src/components/market/PriceChart.tsx`, `clients/web/src/marketData.ts` (indicators)
- Create: `clients/web/src/indicators.ts`, `clients/web/src/indicators.test.ts`
- Docs: `docs-site/src/content/docs/trade/order-entry.md` (chart, book, trades), `docs-site/src/content/docs/concepts/market-data.md` (bar store, what each source offers)

**Interfaces:**
- Consumes: Task 10 `fetchBars`, `useMarketStream`; existing `/orders` and positions queries.
- Produces:
  - `indicators.ts`: `sma(closes, n)`, `ema(closes, n)`, `vwap(candles, sessionStart: (t: number) => number)` (resets at each session start), all returning `(number | null)[]`.
  - `PriceChart`: favourite size tabs `1m 5m 15m 1h 4h 1D` + a menu with `3m 30m 2h 8h 12h 3D 1W 1M`; loads 500 bars, loads 500 more when the visible range reaches the left edge (`subscribeVisibleLogicalRangeChange`); live `bar` frames update/append the last candle (aggregated to the selected size); indicator toggles MA/EMA/VWAP; open orders on this listing as dashed price lines `"<BUY|SELL> <qty> @ <price>"`; position average entry as a solid line `"Entry <qty>"`; tooltip/legend shows `origin` and `product` of the hovered bar; note "No bar history from this source" when `note` is set; Depth view removed.

- [ ] **Step 1: Write failing tests** in `indicators.test.ts`: `sma_matches_hand_values`, `ema_seeds_with_sma`, `vwap_resets_each_session`.
- [ ] **Step 2:** `npm test` → FAIL.
- [ ] **Step 3:** Implement `indicators.ts` and the chart changes; update docs.
- [ ] **Step 4:** `npm test` → PASS; `npx tsc --noEmit -p .` clean; `cargo test` (docs check) green.
- [ ] **Step 5:** Commit `feat(web): Hyperliquid-style chart with stored history, indicators and order lines`.
