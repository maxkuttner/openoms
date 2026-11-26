# Marks and Closes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Value every held listing at a correct, explainable price from its own venue: mid → last → official close → no price, with per-venue source priority set on the Data feeds board.

**Architecture:** A per-venue source policy (`venue_source`) replaces the per-class `provider_feed_policy`; `mark_router` ranks quotes by the listing's venue; `MarkStore` carries last, source and delayed; one pure `resolve()` turns mark + close into a valuation. A `daily_close` table, filled at each venue's session close and on first hold, replaces the 5-minute `daily_stats_poller`. IBKR TWS becomes a streaming quote and close source. The cockpit gets the venue board and source/age labels on positions.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, ibapi =5.7.0, reqwest), React + TypeScript + shadcn/ui.

**Spec:** `docs/superpowers/specs/2026-11-26-marks-and-closes-design.md` (design mock: `docs/superpowers/specs/cockpit-redesign-canvas/AdminDataFeeds.dc.html`)

## Global Constraints

- A listing is priced only from products that relay its own venue (`instrument.venue` code). Never another venue's price, not even as fallback.
- Ladder: mid (fresh two-sided quote) → last (no two-sided quote) → official close → no price. Never zero.
- Fresh = quote received ≤ 60 s ago while the venue is open. Product-to-product failover within a venue: 10 s of silence (`STALE_AFTER_SECS` unchanged).
- Close as mark: valid, counted as priced, labelled with its date; older than 5 sessions of the venue → no price.
- Close kinds: `settlement` (futures), `official_close` (stocks, options), `utc_close` (crypto, 00:00 UTC daily candle).
- Products not relaying the venue's full market (Alpaca `iex`) are listed as `different_market` and never used.
- Default product order when seeding a venue: the venue's own feed, then broker relays, then vendors.
- `provider_feed_policy`, `daily_stats_poller`, `DailyStatsStore`, `gateway::md::daily_stats` and `/admin/feeds` are removed (no compat shims).
- Cockpit: shadcn/ui only. Public repo: no server names.
- DB tests `#[ignore]`, throwaway DB harness (`OMS_TEST_DATABASE_URL`); never `--ignored` without `--skip real_docker`; never the `.env` DB.
- Build: `OPENSSL_ROOT_DIR=/opt/homebrew/opt/openssl@3`.

## Review Focus

1. Weekend / holiday: a stock held Saturday shows Friday's close labelled with its date, counted as priced. → Task 4 test `weekend_stock_uses_friday_close`.
2. CME overnight session (opens 17:00 CT, closes 16:00 CT next day): a quote at 20:00 CT is "venue open". → Task 4 test `cme_evening_is_open`.
3. A quote for `BTCUSDT@BINANCE` arriving from the Bybit feed (same symbol) must not become the mark. → Task 3 test `quote_from_a_product_not_relaying_the_venue_is_ignored`.
4. A newly bought listing gets yesterday's close immediately, so Day P&L isn't blank. → Task 5 test `first_hold_backfills_previous_close`.
5. IBKR market-data line limit reached: further listings show "no price: IBKR line limit", not a silent gap. → Task 6 test `beyond_the_line_limit_is_reported`.

---

### Task 1: Schema — venue sources, daily closes, venue open time

**Files:** Create `db/migrations/ods/oms/0081_VENUE_SOURCES_AND_CLOSES.sql`, `db/migrations/ods/public/0030_CALENDAR_OPEN_TIME.sql`; modify `src/setup/database/assets.rs` (migration counts), `db/scripts/seed_calendars.sql`.

**Produces:**
- `venue_source(venue TEXT, product TEXT, rank INT, enabled BOOL DEFAULT true, PRIMARY KEY(venue, product))` (oms schema); `DROP TABLE provider_feed_policy`.
- `daily_close(instrument_id BIGINT, session_date DATE, price NUMERIC NOT NULL, kind TEXT CHECK IN ('settlement','official_close','utc_close'), source TEXT NOT NULL, fetched_at TIMESTAMPTZ DEFAULT now(), PRIMARY KEY(instrument_id, session_date))`.
- `calendar.open_time TIME NULL` (public); seeds: XNYS/XNAS 09:30 America/New_York (close 16:00), XCME 17:00 America/Chicago (close 16:00, wraps overnight). No calendar row for a venue = open 24/7 (crypto).

- [ ] Test (ignored DB) `venue_sources_and_closes_exist`: insert a `venue_source` row and a `daily_close` row with each kind; a bad kind fails; `provider_feed_policy` no longer exists; XCME calendar `open_time = 17:00`.
- [ ] RED → write migrations → GREEN; update migration-count tests.
- [ ] Commit `feat(db): per-venue sources, daily closes, calendar open time`.

### Task 2: Product registry and venue policy

**Files:** Create `crates/gateway/src/md/products.rs`, `src/venue_sources.rs`; modify `crates/gateway/src/md/mod.rs`, `src/main.rs` (seed at boot).

**Produces:**
- `pub struct Product { pub code: &'static str, pub provider: &'static str, pub label: &'static str, pub covers: fn(&str /*venue*/) -> bool, pub quotes: bool, pub closes: bool, pub kind: ProductKind }`, `pub enum ProductKind { OwnFeed, BrokerRelay, Vendor, DifferentMarket }`; `pub fn products() -> Vec<Product>` listing: each crypto exchange feed (OwnFeed, covers its own venue code), `IBKR_TWS` (BrokerRelay; covers every MIC venue in `ibkr_tws::exchanges`), `DATABENTO_OPRA` (Vendor; `OPRA`), Alpaca (`DifferentMarket` when its configured feed is `iex`, `BrokerRelay` for `sip`). `code` equals the `Quote.source_code` each feed already emits.
- `pub struct VenuePolicy` with `pub async fn load(pool) -> Result<VenuePolicy, sqlx::Error>`, `pub fn rank(&self, venue: &str, product: &str) -> Option<usize>` (None = not listed, disabled, or DifferentMarket), `pub fn order(&self, venue: &str) -> Vec<(String, bool)>`.
- `pub async fn seed(pool, venues: &[String]) -> Result<u64, sqlx::Error>`: for each venue, insert missing covering products in default order (OwnFeed, BrokerRelay, Vendor, DifferentMarket last + `enabled=false`), keep existing rows untouched. Run at boot for `SELECT DISTINCT venue FROM instrument WHERE status='ACTIVE'`.

- [ ] Unit tests: `binance_feed_covers_only_binance`, `ibkr_covers_cme_and_xnys_not_binance`, `alpaca_iex_is_a_different_market`. DB tests: `seed_orders_own_feed_then_broker_then_vendor`, `seed_keeps_a_user_order`, `disabled_and_different_market_have_no_rank`.
- [ ] RED → implement → GREEN. Commit `feat(md): data products and per-venue source policy`.

### Task 3: Mark router ranks by venue

**Files:** Modify `src/mark_router.rs`, `src/marks.rs`, `crates/dataprovider/src/quote.rs`.

**Consumes:** `VenuePolicy::rank`.
**Produces:** `Quote` gains `last: Option<f64>` and `delayed: bool` (feeds set them; default None/false). `Mark { bid, ask, last: Option<f64>, ts, source: &'static str, delayed: bool }`. Router caches `venue_of(instrument_id)` (like `class_of`), drops quotes whose product has no rank for that venue, keeps 10 s failover. Policy reloads when the board saves (a `reload()` hook or `watch` channel).

- [ ] Tests (adapt existing): `quote_from_a_product_not_relaying_the_venue_is_ignored` (Review Focus 3: Bybit-feed quote for a BINANCE listing), `worse_ranked_relay_takes_over_once_primary_goes_quiet` (two relays of XCME), `disabled_product_is_ignored`, `last_only_quote_is_kept_as_last` (bid=ask=0, last=Some).
- [ ] RED → implement → GREEN. Commit `feat(marks): rank quotes by the listing's own venue`.

### Task 4: Valuation ladder

**Files:** Create `src/valuation.rs`; modify `src/marks.rs` (calendar cache helper may live in `src/venue_calendar.rs`).

**Produces:**
- `pub fn venue_open(cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> bool` — None = always open; open_time > close_time wraps overnight; weekends (Sat/Sun local) and `calendar_holiday` dates closed.
- `pub fn sessions_since(cal: Option<&VenueCalendar>, date: NaiveDate, now) -> u32`.
- `pub enum Step { Mid, Last, Close }`; `pub enum Valuation { Priced { price: f64, step: Step, source: String, delayed: bool, as_of: DateTime<Utc>, close_date: Option<NaiveDate> }, NoPrice { reason: String } }`.
- `pub fn resolve(mark: Option<&Mark>, close: Option<&Close>, cal: Option<&VenueCalendar>, now: DateTime<Utc>) -> Valuation` with constants `FRESH_SECS = 60`, `MAX_CLOSE_SESSIONS = 5`; `pub struct Close { price: f64, session_date: NaiveDate, kind: String, source: String }`.

- [ ] Tests: `fresh_two_sided_quote_is_mid`, `stale_quote_while_open_falls_to_close`, `last_only_is_last`, `weekend_stock_uses_friday_close` (Review Focus 1), `cme_evening_is_open` (Review Focus 2: 20:00 CT open; 16:30 CT closed), `crypto_has_no_calendar_and_is_always_open`, `close_older_than_5_sessions_is_no_price`, `nothing_is_no_price` (reason "no data source set up" when venue has no enabled product — pass via a flag or let caller supply reason), `delayed_mark_keeps_delayed_flag`.
- [ ] RED → implement → GREEN. Commit `feat(valuation): mid, last, close or no price`.

### Task 5: Daily close store and scheduling

**Files:** Create `src/closes.rs`, `crates/gateway/src/md/closes.rs` (trait); modify `src/main.rs`, `src/market_data.rs` (first-hold hook).

**Produces:**
- `#[async_trait] pub trait CloseSource: Send + Sync { fn product(&self) -> &'static str; async fn close(&self, inst: &InstrumentRef, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, String>; }`, `pub enum CloseKind { Settlement, OfficialClose, UtcClose }`; a registry `CloseSources` the reload path fills from live connections/feeds.
- `pub async fn fetch_close(pool, sources, policy, inst, session) -> Result<bool, String>`: walk the venue's ordered enabled products that have `closes`, first `Some` wins, upsert `daily_close`.
- `pub async fn run(pool, sources, policy)`: loop; for each venue, at its session close + 15 min (crypto: 00:05 UTC) fetch the just-closed session for held listings; retry failures every 10 min until the next session.
- `pub async fn backfill(pool, sources, policy, instrument_ids)`: fetch the previous session if missing; called at boot for all held and from `market_data` when an instrument newly enters the held set.

- [ ] Tests (fake CloseSource): `first_hold_backfills_previous_close` (Review Focus 4), `closes_follow_the_venue_product_order` (first product None → second used), `an_existing_close_is_not_refetched`, `failed_fetch_is_retried_later`, `settlement_kind_is_stored_for_futures`.
- [ ] RED → implement → GREEN. Commit `feat(closes): official closes per session, backfilled on first hold`.

### Task 6: Provider close fetchers and IBKR live quotes

**Files:** Crypto connectors' `adapter.rs` (Binance, Bybit, OKX, Coinbase: REST 1d kline for the session date at 00:00 UTC), `crates/gateway/src/connectors/ibkr_tws/{client.rs,adapter.rs,stream.rs}` (close + quotes), Databento OPRA close (statistics/ohlcv-1d via its historical API, `crates/gateway/src/md/opra.rs`).

**Produces:**
- Each crypto connector implements `CloseSource` (`UtcClose`).
- IBKR: `TwsClient::daily_close(con_id, sec_type, exchange, session) -> Result<Option<(f64, CloseKind)>, TwsError>` (historical daily bar; futures → `Settlement`), and a `QuoteSource` that streams `reqMktData` for held IBKR listings, emitting `Quote { bid, ask, last, delayed, source_code: "IBKR_TWS" }` (delayed = IBKR delayed tick types / market data type 3). Cap concurrent lines at `IBKR_MAX_LINES = 90`; listings beyond it are not subscribed and reported.
- `pub fn unsubscribed_reason(instrument_id) -> Option<String>` (e.g. "IBKR line limit") surfaced to valuation's NoPrice reason.

- [ ] Tests: crypto kline parsing from fixture JSON for each exchange (`binance_daily_close_parses` …); IBKR with FakeTws: `ibkr_streams_quotes_for_held_listings`, `delayed_ticks_mark_the_quote_delayed`, `futures_close_is_settlement`, `beyond_the_line_limit_is_reported` (Review Focus 5).
- [ ] RED → implement → GREEN. Commit `feat(md): exchange and IBKR closes; IBKR live quotes`.

### Task 7: Valuation in the API; remove the old poller

**Files:** Modify `src/handlers.rs` (`load_positions` ~L581, `get_marks` ~L1483), `src/positions.rs` (`Position` ~L159), portfolio totals endpoint(s), `src/app_state.rs`, `src/reload.rs`; delete `src/daily_stats.rs`, `src/daily_stats_poller.rs`, `crates/gateway/src/md/daily_stats.rs`; regenerate `docs/openapi.json`.

**Produces:** `Position` gains `mark_step: Option<String>` (`mid|last|close`), `mark_source: Option<String>`, `mark_delayed: bool`, `mark_close_date: Option<NaiveDate>`, `no_price_reason: Option<String>`; `mark`/`market_value`/`unrealized_pnl` None when NoPrice. Day P&L uses `daily_close` of the previous session. Portfolio totals return `unpriced: u32` with totals over priced positions only. `MarkRow` gains `step`, `source`, `delayed`, `as_of`, `close_date`, `prev_close` from `daily_close`.

- [ ] Tests: `position_valued_from_close_on_weekend`, `no_price_position_has_no_value_and_a_reason`, `totals_skip_unpriced_and_count_them`, `day_pnl_uses_previous_session_close`; existing handler tests adapted; `cargo build` with no references to removed modules.
- [ ] RED → implement → GREEN. Commit `feat(positions): explainable marks; drop the previous-close poller`.

### Task 8: Venue sources admin API

**Files:** Create `src/venue_sources_api.rs`; modify `src/main.rs` (routes, OpenAPI), remove `admin::list_feeds` + `/admin/feeds`, `src/feeds.rs` if unused.

**Produces (admin-only):**
- `GET /admin/venue-sources` → `[{ venue, label, listings_held, exclusive: bool, products: [{ code, provider, label, kind, status: "live"|"delayed"|"down"|"off"|"not_set_up"|"not_subscribed"|"different_market", covers: u32, rank: u32|null, enabled, note: string|null }] }]` — rows for every venue with held or catalog listings; `status` from stream health + product kind + connection presence.
- `PUT /admin/venue-sources/{venue}` body `{ order: [code], disabled: [code] }` → 204; rejects codes not covering the venue (422); triggers the mark router policy reload.
- `GET /admin/venue-sources/check?symbol=ESZ6` → `{ listing, winner: {code,label,status}|null, backups: [..], skipped: [{code,label,reason}] }`.

- [ ] Tests (ignored DB + handler): `venues_list_products_in_policy_order`, `saving_an_order_reloads_the_router`, `a_product_not_covering_the_venue_is_refused`, `check_explains_winner_backups_and_skips`, `non_admin_is_forbidden`.
- [ ] RED → implement → GREEN; regenerate openapi. Commit `feat(admin): per-venue data source API`.

### Task 9: Cockpit — Data feeds board and price labels

**Files:** Rewrite `clients/web/src/pages/admin/DataFeeds.tsx`; create `clients/web/src/venueSources.ts` (+ `venueSources.test.ts`); modify `clients/web/src/api/types.ts`, `clients/web/src/api/hooks.ts`, `clients/web/src/pages/trading/Positions.tsx`, `clients/web/src/pages/trading/Portfolios.tsx`.

**Consumes:** Task 8 API, Task 7 fields.
**Produces:** the board per `cockpit-redesign-canvas/AdminDataFeeds.dc.html`: venue rows, product chips (drag via shadcn-compatible reorder or arrow buttons; status dot, coverage, dashed when unusable), "exchange's own feed only" / "⚠ no backup relay" / "● no price: set up a source", change preview ("6 listings move from IBKR to Databento") with Save/Discard, details panel, Check an instrument. Positions/Portfolios: price cell tooltip/sub-label "IBKR · delayed · 12 s" / "close 2026-11-21"; "no price" with reason; totals "3 of 42 positions without a price". Feed connections credentials drawer kept.
- Pure helpers in `venueSources.ts`: `moveProduct(order, code, dir)`, `changeSummary(before, after, venues)`, `rowWarnings(row)`, `priceLabel(position, now)`.

- [ ] Tests (node --test): each helper incl. `changeSummary` text exactly "CME: 6 listings move from IBKR to Databento", `priceLabel` for mid/last/close/no price/delayed.
- [ ] RED → implement → GREEN; `npm --prefix clients/web test` and `run build`. Commit `feat(cockpit): data sources board and price provenance`.

### Task 10: Docs

**Files:** docs-site market-data/data-feeds page (find with grep "Data feeds"), IBKR page (live quotes, line limit, delayed), configuration reference if keys change.

- [ ] Document the per-venue rule, the ladder and labels, closes, the board; `graft build`. Commit `docs: per-venue market data, marks and closes`.
