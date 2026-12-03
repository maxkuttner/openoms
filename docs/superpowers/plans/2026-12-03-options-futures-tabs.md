# Options and Futures Tabs Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Pick an underlying in Trade and see its options (and, for futures roots, its futures) in tabs next to the chart, with contracts loaded on demand from whichever provider the Data feeds order names, for any broker or exchange.

**Architecture:** Derivatives markets become reference data (`derivative_market`); providers plug in through gateway capabilities (`ContractSource` to list contracts, `ContractRouting` to trade them) registered per product/broker like `BarSource`. The binary stores contracts under one canonical identity per market, serves `/instruments/{id}/derivatives`, runs on-demand load jobs, and streams chain quotes over the existing `/market/stream` socket. The web replaces the search dialog's options/futures steps with Options/Futures tabs.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, ibapi), React + TS with shadcn/ui.

**Spec:** `docs/superpowers/specs/2026-12-03-options-futures-tabs-design.md`

## Global Constraints

- The market is the source of both its contracts and its prices; providers are only relays. Never another market's price or contract list on a contract.
- Nothing outside a connector names a provider: no provider codes in the Trade screen, the contract model, the derivatives-market table semantics or routing rules.
- Labels read market first, relay second: `<market> — via <relay> · Delayed` or `<market> — direct`.
- Options tab for every instrument a `derivative_market` listing rule matches; when none are listed: **"No options available for <symbol>"**. No source: "No contract source for <market>: set up a source". No entitled quoting product: "No quotes for <market>: set up a source".
- Futures tab only when the pick is a futures root or one of its contracts; basis vs the front month; no root-to-underlying link.
- Contract source = first product in the market's Data feeds order that declares the kind; on failure the next one.
- One canonical identity per contract per market (OCC symbol for the consolidated US options market; the exchange's own symbol otherwise), deduped across sources; provider ids only in routing/listing maps.
- Live chain quotes only for the visible expiry, ±10 strikes around the money, owner priority Viewed, released with the existing 30 s grace.
- Chains load on demand (deduped per underlying + market) and refresh daily for viewed/held underlyings; expired contracts leave via the existing expiry sweep.
- No probe on header pick; whether contracts exist is learned when a tab opens.
- Seed optionable classes: equities, ETFs/ADRs, indices, futures (options on futures), crypto spot on markets with crypto options rows (none seeded yet). Options, FX spot, bonds: no rule.
- Cockpit UI: shadcn/ui + app theme. Single user, pre-release: no compat shims.
- Tests: never the `.env` database; ignored DB tests only on a throwaway Postgres (`OMS_TEST_DATABASE_URL`); always `--skip real_docker` with `--ignored`.
- Public repo: no references to the user's servers.

## Review Focus

1. An underlying whose source answers "no options" (e.g. a fresh small-cap): tab says "No options available for <symbol>", no reload loop on every tab open (cached `not_listed` until the daily refresh). → Task 5 `empty_answer_is_cached_as_not_listed`.
2. The first contract source fails (provider down, not connected): the next capable product is tried; if none succeeds the tab shows the error, not "No options". → Task 5 `failing_source_falls_through_and_reports`.
3. The same contract listed by two providers (OCC from one, provider ids from another): one instrument, both routes. → Task 4 `same_contract_from_two_sources_is_one_instrument`.
4. A trader flips expiries quickly: chain quote subscriptions follow the visible expiry, old ones released, no line pile-up. → Task 6 `changing_watch_set_releases_old_ids`.
5. Ordering a contract through a broker that didn't list it: routing resolves lazily at order time or refuses with a clear reason. → Task 3 `lazy_route_resolves_or_refuses`.

---

### Task 1: Derivatives markets as reference data

**Files:**
- Create: `db/migrations/ods/public/0033_DERIVATIVE_MARKET.sql`, `src/derivative_markets.rs`
- Modify: `src/main.rs` (module), `src/setup/database/assets.rs` (public migration count 32 → 33)

**Interfaces:**
- Produces:
  - Table `derivative_market(venue TEXT REFERENCES venue(code), kind TEXT CHECK (kind IN ('options','futures')), label TEXT NOT NULL, underlying_asset_classes TEXT[] NOT NULL, underlying_venues TEXT[] NULL /* NULL = any */, own_roots BOOLEAN NOT NULL DEFAULT false /* lists contracts on its own futures roots */, identity_scheme TEXT CHECK (identity_scheme IN ('occ','exchange')), default_multiplier NUMERIC NULL, exercise_style TEXT NULL, settlement TEXT NULL, PRIMARY KEY (venue, kind))`.
  - Table `derivative_listing(underlying_id BIGINT REFERENCES public.instrument(id) ON DELETE CASCADE, venue TEXT, kind TEXT, status TEXT CHECK (status IN ('ready','not_listed','failed')), product TEXT NULL, error TEXT NULL, checked_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (underlying_id, venue, kind))`.
  - Seed rows: `('OPRA','options','US listed options', '{EQUITY,INDEX}', '{XNAS,XNYS,ARCX,XASE,BATS,IEXG}', false,'occ',100,'AMERICAN','PHYSICAL')`; futures rows for each `DISTINCT venue FROM future_root` (`own_roots=true`, `identity_scheme='exchange'`, label = venue's name).
  - `pub struct DerivativeMarket { venue: String, kind: MarketKind, label: String, underlying_asset_classes: Vec<String>, underlying_venues: Option<Vec<String>>, own_roots: bool, identity_scheme: IdentityScheme }`, `pub enum MarketKind { Options, Futures }`, `pub enum IdentityScheme { Occ, Exchange }`.
  - `pub async fn load(pool) -> sqlx::Result<Vec<DerivativeMarket>>`.
  - `pub fn markets_for(markets: &[DerivativeMarket], inst: &UnderlyingInfo) -> Vec<&DerivativeMarket>` where `UnderlyingInfo { asset_class, instrument_class, venue, future_root: Option<String> }`: options markets match by asset class + venue (OPTION instruments never match); futures markets match only when `future_root` is set and the root's venue equals the market venue.

- [ ] **Step 1: Failing tests** (`derivative_markets.rs`): `us_equity_matches_the_options_market` (EQUITY/SPOT on XNAS → OPRA options), `an_option_never_has_options`, `fx_spot_matches_nothing`, `a_futures_root_matches_its_venues_futures_market` (root ES on XCME → XCME futures), `an_index_spot_matches_options_not_futures`; ignored DB test `seed_has_opra_and_futures_venues`.
- [ ] **Step 2:** `cargo test --bin oms derivative_markets` → FAIL.
- [ ] **Step 3:** Migration + module.
- [ ] **Step 4:** Unit tests pass; DB test on the throwaway DB passes.
- [ ] **Step 5:** Commit `feat: derivatives markets as reference data`.

### Task 2: Contract capability types and OCC symbology (gateway)

**Files:**
- Create: `crates/gateway/src/md/contracts.rs`, `crates/gateway/src/md/occ.rs`
- Modify: `crates/gateway/src/md/mod.rs`, `crates/gateway/src/md/products.rs` (`Product.contracts`), `crates/gateway/src/connectors/mod.rs` (`Connector::contract_sources`)

**Interfaces:**
- Produces:
  - `pub enum ContractKindTag { Options, Futures }` (serde `snake_case`).
  - `pub struct ListedContract { pub kind: ContractKindTag, pub underlying_symbol: String, pub expiry: NaiveDate, pub right: Option<OptionRight /* Call|Put */>, pub strike: Option<Decimal or f64>, pub multiplier: f64, pub exchange_symbol: Option<String>, pub provider_id: Option<String> }`.
  - `#[async_trait] pub trait ContractSource: Send + Sync { fn product(&self) -> &'static str; fn kinds(&self) -> &'static [ContractKindTag]; async fn list(&self, market_venue: &str, kind: ContractKindTag, underlying: &InstrumentRef) -> Result<Vec<ListedContract>, String>; }` — `Ok(vec![])` means "the market lists none".
  - `pub struct ContractSources` registry (`new/set/remove/get(product)`) like `BarSources`.
  - `Product.contracts: &'static [ContractKindTag]` (all existing products `&[]` in this task).
  - `Connector::contract_sources(&self) -> Vec<Arc<dyn ContractSource>> { vec![] }` (public ones; connection-bound ones are registered by the binary where close/bar sources are).
  - `occ::symbol(underlying: &str, expiry: NaiveDate, right: OptionRight, strike: f64) -> String` (unpadded OCC: root + YYMMDD + C/P + strike×1000 zero-padded to 8, e.g. `SPY260918C00770000`) and `occ::parse(&str) -> Option<(String, NaiveDate, OptionRight, f64)>`.

- [ ] **Step 1: Failing tests**: `occ_round_trips` (SPY 2026-09-18 C 770 ↔ `SPY260918C00770000`; strike 2.5 → `00002500`), `occ_rejects_garbage`, `registry_get_set_remove`, `products_declare_no_contracts_yet`.
- [ ] **Step 2:** `cargo test -p gateway md::` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** PASS; `cargo build` clean.
- [ ] **Step 5:** Commit `feat(gateway): contract source capability and OCC symbology`.

### Task 3: Contract routing capability (broker side)

**Files:**
- Create: `crates/gateway/src/routing.rs`
- Modify: `crates/gateway/src/lib.rs`, `src/order_entry.rs` (use routing when a contract has no `broker_instrument` row for the chosen broker)

**Interfaces:**
- Consumes: Task 2 `ListedContract`, `occ`.
- Produces:
  - `pub struct ContractRef { pub market_venue: String, pub kind: ContractKindTag, pub canonical_symbol: String, pub underlying_symbol: String, pub expiry: NaiveDate, pub right: Option<OptionRight>, pub strike: Option<f64>, pub multiplier: f64 }`.
  - `pub struct BrokerRoute { pub broker_symbol: String, pub broker_exchange: Option<String>, pub native_id: Option<String> }`.
  - `#[async_trait] pub trait ContractRouting: Send + Sync { fn broker_code(&self) -> &'static str; fn trades(&self, market_venue: &str, kind: ContractKindTag) -> bool; async fn route(&self, c: &ContractRef) -> Result<BrokerRoute, String>; }` registered in `ContractRoutes` (by broker code).
  - Binary: `pub async fn ensure_route(state, instrument_id, broker_code) -> Result<(), ApiError>` called from order entry before routing; inserts the `broker_instrument` row from `route()`; a broker that `!trades(...)` → 422 `"<broker> cannot trade <market label>"`.

- [ ] **Step 1: Failing tests** (fake routing): `lazy_route_resolves_or_refuses` (missing row + trading broker → row inserted, order proceeds; non-trading broker → 422 with that copy), `existing_route_is_not_reresolved`.
- [ ] **Step 2:** `cargo test -p gateway routing` and `cargo test --bin oms order_entry -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** PASS; full `cargo test --bin oms` green.
- [ ] **Step 5:** Commit `feat: contract routing capability for any broker`.

### Task 4: Contract store (canonical identity, upsert)

**Files:**
- Create: `src/contracts.rs`
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: Tasks 1–2.
- Produces:
  - `pub fn canonical_symbol(market: &DerivativeMarket, c: &ListedContract) -> Result<String, String>` (`Occ` → `occ::symbol`; `Exchange` → `c.exchange_symbol` required).
  - `pub async fn upsert(pool, market: &DerivativeMarket, underlying_id: i64, product: &str, contracts: &[ListedContract]) -> sqlx::Result<UpsertSummary { inserted, updated }>`: one `instrument` per (venue, canonical symbol) with `instrument_class` `OPTION`/`FUTURE`, `instrument_derivative` (underlying_id, option_kind, strike, expiry_date), and when `provider_id`/`exchange_symbol` is given a per-product listing row so the product's feed can quote it (reuse the existing provider-mapping table the feeds read; find it via `ibkr_listings`/`broker_instrument`).
  - Migration (if needed) to re-key existing option instruments: venue `OPRA`, symbol = OCC; merges duplicates (keeps the lower id, repoints `broker_instrument`, positions and orders by instrument id). Bump the public migration count accordingly.

- [ ] **Step 1: Failing ignored DB tests**: `same_contract_from_two_sources_is_one_instrument` (OCC from source A, provider id from source B → one instrument, both mappings), `upsert_is_idempotent`, `exchange_scheme_requires_exchange_symbol`, `rekey_migration_merges_duplicate_options`.
- [ ] **Step 2:** `cargo test --bin oms contracts -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat: contract store with one identity per market`.

### Task 5: Derivatives API and on-demand load jobs

**Files:**
- Create: `src/derivatives_api.rs`
- Modify: `src/main.rs` (routes, daily refresh task), `docs/openapi.json`

**Interfaces:**
- Consumes: Tasks 1, 2, 4; `VenuePolicy::order`; data plans entitlement; jobs (`jobs` module used by universe loads).
- Produces:
  - `GET /instruments/{id}/derivatives` → `[{ kind, venue, market_label, relay: {product, label} | null, status: "ready"|"loading"|"not_listed"|"no_source"|"failed", error, expiries: ["YYYY-MM-DD"], quotes_available: bool }]` — one entry per matching market; `relay` = first product in the venue's order declaring the kind with a registered `ContractSource`; `quotes_available` = any ranked, entitled quoting product on the venue.
  - `POST /instruments/{id}/derivatives/{venue}/{kind}/load` → job id (deduped: a running job for the same key is returned).
  - Job: try products in order; first `Ok` → `contracts::upsert`, listing status `ready` (or `not_listed` when empty); all `Err` → `failed` with the last error.
  - `GET /instruments/{id}/options?venue=&expiry=` → chain rows `{strike, call: {instrument_id, symbol}|null, put: …}`; `GET /instruments/{id}/futures?venue=` → contracts `{instrument_id, symbol, expiry, perpetual}` sorted.
  - Daily refresh (02:00 UTC) for underlyings viewed in the last 7 days or held.

- [ ] **Step 1: Failing tests** (fake sources, isolated DB): `empty_answer_is_cached_as_not_listed` (second GET doesn't start a job), `failing_source_falls_through_and_reports` (A errs, B ok → ready via B; both err → failed + error), `no_capable_product_is_no_source`, `concurrent_loads_share_one_job`, `chain_groups_calls_and_puts_by_strike`.
- [ ] **Step 2:** `cargo test --bin oms derivatives_api -- --ignored --skip real_docker` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** PASS; openapi regenerated (`cargo run -- openapi > docs/openapi.json`).
- [ ] **Step 5:** Commit `feat: derivatives API with on-demand contract loads`.

### Task 6: Chain quotes over the market stream

**Files:**
- Modify: `src/market_stream.rs`, `docs/openapi.json`

**Interfaces:**
- Consumes: `MdHandle::subscribe(owner, Priority::Viewed, …)`, marks/quotes.
- Produces: client → server message `{"type":"watch","instrument_ids":[…]}` (max 50 ids; replaces the socket's previous watch set); owner `chain:<socket-id>` at `Priority::Viewed`, released with `VIEW_GRACE` on close or when replaced. Server → client frame `{"type":"quotes","items":[{"id","bid","ask","last","delayed"}]}` at most 1/s, only changed ids.

- [ ] **Step 1: Failing tests**: `watch_subscribes_as_viewed`, `changing_watch_set_releases_old_ids`, `watch_caps_at_fifty`, `quotes_frame_throttled_and_only_changed`.
- [ ] **Step 2:** `cargo test --bin oms market_stream` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat: chain quotes over the market stream`.

### Task 7: First contract sources and routing implementations

**Files:**
- Modify: connector modules only (`crates/gateway/src/connectors/ibkr_tws/*`, `crates/gateway/src/connectors/alpaca/*`), `crates/gateway/src/md/products.rs` (their `contracts` declarations), `src/reload.rs` (register/remove per connection, like bar sources), `src/futures/sync.rs` (becomes a thin daily caller of the futures `ContractSource`)

**Interfaces:**
- Consumes: Tasks 2, 3.
- Produces: per connector, inside its module only: a `ContractSource` (options via the provider's option-chain/contract APIs; futures via the existing roots sync logic) and a `ContractRouting` (OCC/exchange symbol → the broker's instrument, resolving ids lazily). Products declare `contracts` accordingly; a provider without an options quote feed declares `contracts` but keeps `quotes: false` on that market. IBKR option instruments resolve to venue `OPRA` with the OCC symbol (resolve.rs).

- [ ] **Step 1: Failing tests** (fake clients): options listing maps to `ListedContract` with right/strike/expiry/multiplier; futures listing reproduces today's `sync_roots` contracts; routing builds the broker symbol from OCC; pacing respected (existing limiter).
- [ ] **Step 2:** `cargo test -p gateway` → FAIL.
- [ ] **Step 3:** Implement; keep provider specifics inside the connector directories.
- [ ] **Step 4:** `cargo test -p gateway` and `cargo test --bin oms` PASS.
- [ ] **Step 5:** Commit `feat: first contract sources and routes`.

### Task 8: Trade header and Options tab (web)

**Files:**
- Create: `clients/web/src/derivatives.ts` (+ `.test.ts`), `clients/web/src/components/market/OptionsTab.tsx`
- Modify: `clients/web/src/pages/trading/Trade.tsx`, `clients/web/src/components/trading/InstrumentHeader.tsx`, `clients/web/src/marketStream.ts` (watch message + quotes frames)

**Interfaces:**
- Consumes: Tasks 5, 6.
- Produces:
  - `derivatives.ts`: `tabsFor(entries) -> ("chart"|"options"|"futures")[]`, `statusCopy(entry, symbol) -> string | null` (exact copy from Global Constraints), `atmIndex(strikes, underlyingPrice)`, `visibleIds(chain, atm, 10)`, `relayLine(entry, delayed) -> string` (`"<market> — via <relay>"`, `" · Delayed"`, or `"— direct"` when relay label equals market label).
  - Options tab per the artboard: market switch, expiry chips, chain grid (bid/ask/last, ITM shading, ATM row), Single | Strategy switch (Strategy feeds the existing `StrategyTicket`), notices; clicking bid/ask puts the contract on the ticket at that price, `← back to <underlying>` restores.

- [ ] **Step 1: Failing tests** (`derivatives.test.ts`): copy for each status, ATM pick, visible window clamps at chain ends, relay line forms.
- [ ] **Step 2:** `cd clients/web && npm test` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `npm test` PASS; `npx tsc --noEmit -p .` clean.
- [ ] **Step 5:** Commit `feat(web): options tab in Trade`.

### Task 9: Futures tab, root search, search dialog retired, Data feeds badge, docs

**Files:**
- Create: `clients/web/src/components/market/FuturesTab.tsx`
- Modify: `InstrumentHeader.tsx` (search also returns futures roots; picking a root picks its front month), `Trade.tsx`, remove `InstrumentSearchModal.tsx` and its uses, `clients/web/src/pages/admin/DataFeeds.tsx` (Contracts badge, "No contract source" row warning), `docs-site/src/content/docs/trade/order-entry.md`, `docs-site/src/content/docs/concepts/market-data.mdx` (derivatives markets, contract sources)

**Interfaces:**
- Consumes: Task 5 futures endpoint, Task 8 helpers.
- Produces: Futures tab (contract, expiry, bid, ask, last, basis vs front month), venue switch when several futures markets; header root search; board badge.

- [ ] **Step 1: Failing tests**: `basisVsFrontMonth`, root search result mapping, board warning text.
- [ ] **Step 2:** `npm test` → FAIL.
- [ ] **Step 3:** Implement; docs.
- [ ] **Step 4:** `npm test`, `npx tsc --noEmit -p .`, docs build (`cd docs-site && npx astro build`) PASS.
- [ ] **Step 5:** Commit `feat(web): futures tab, root search, contracts on the data feeds board`.
