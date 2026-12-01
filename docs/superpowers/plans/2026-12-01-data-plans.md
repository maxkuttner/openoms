# Data plans Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Know which market data each connection is entitled to (per venue: realtime / delayed / other market / none), by detection, runtime observation or a manual choice, and show it on the board and in the connection drawer.

**Architecture:** Plans and the detect hook live on the gateway's existing `Connector` trait (`crates/gateway/src/connectors/mod.rs`); runtime observations go into a process-wide gateway registry the server flushes to a new `oms.connection_entitlement` table. A pure `resolve` in the binary turns stored evidence plus the connection's `data_plan` setting into one level per (connection, product, venue), which the Data feeds board reads.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, reqwest), React + TS with shadcn/ui.

**Spec:** `docs/superpowers/specs/2026-12-01-data-plans-design.md`

## Global Constraints

- Levels: `realtime`, `delayed`, `other_market`, `none`; `unknown` when nothing is known (behave exactly as today).
- Manual beats Auto; within Auto the newest evidence (detected or observed) wins.
- Entitlement is per connection; a product's board status for a venue takes the best level among its connections (realtime > delayed > other_market > none).
- Detect runs on **Test**, on connect, on **Re-check**, and once a day; never in a loop. Observations: one write per change.
- Plans never change pricing rules in this plan: a product with no feed stays "listed only"; Alpaca has no feed.
- First wave: framework, Alpaca detect, IBKR observe, UI. Databento: not in this plan.
- Cockpit UI: shadcn/ui only. Single user, pre-release: no compat shims.
- Tests: never the `.env` database; ignored DB tests only on a throwaway Postgres; always `--skip real_docker` with `--ignored`.
- Public repo: no references to the user's servers.

## Review Focus

1. A connection on Auto with no evidence yet (fresh install, Alpaca never tested): board and pricing identical to today. → Task 4 `unknown_changes_nothing`.
2. Alpaca probe fails for a reason other than the plan (network, timeout, 401 bad key, 5xx): stored result unchanged, error shown, never recorded as Basic. → Task 2 `only_a_plan_refusal_means_basic`.
3. Manual plan set, then observations disagree: manual still wins, the drawer shows the newest evidence too. → Task 4 `manual_beats_newer_evidence`.
4. A connection deleted: its entitlement rows go with it. → Task 4 FK `ON DELETE CASCADE` test.
5. IBKR lines flapping delayed/realtime or reconnecting: one observation per change, not per tick; a reconnect does not drop to `none`. → Task 3 `one_observation_per_change`.

---

### Task 1: Plan model and Connector hooks

**Files:**
- Create: `crates/gateway/src/md/plans.rs`
- Modify: `crates/gateway/src/md/mod.rs` (add `pub mod plans;`), `crates/gateway/src/connectors/mod.rs:152-190` (trait `Connector`)

**Interfaces:**
- Produces:
  - `pub enum Level { Realtime, Delayed, OtherMarket, None }` (serde `snake_case`, `Ord` with `Realtime` best) and `fn as_str(&self) -> &'static str`.
  - `pub struct Plan { pub id: &'static str, pub label: &'static str, pub grants: &'static [(&'static [&'static str], Level)] }` (venue MIC sets).
  - `pub struct Detected { pub plan: Option<&'static str>, pub grants: Vec<(String, Level)>, pub reason: String }`.
  - `pub struct Observation { pub connection: String, pub product: &'static str, pub venue: String, pub level: Level, pub reason: String, pub at: DateTime<Utc> }`.
  - `pub fn observations() -> &'static Observations` with `fn report(&self, o: Observation) -> bool` (true only when the level for (connection, product, venue) changed) and `fn drain(&self) -> Vec<Observation>` (changes since the last drain).
  - On `Connector`: `fn data_plans(&self) -> &'static [Plan] { &[] }` and `fn detect_plan<'a>(&'a self, env: &'a str, creds: &'a BrokerCredentials) -> Option<BoxFuture<'a, Result<Detected, String>>> { None }` (None = cannot detect).

- [ ] **Step 1: Write failing tests** in `plans.rs`: `level_order_prefers_realtime` (`Realtime > Delayed > OtherMarket > None`), `report_is_true_only_on_change` (same level twice → second `false`; new level → `true`), `drain_returns_changes_once`.
- [ ] **Step 2:** `cargo test -p gateway md::plans` → FAIL (module missing).
- [ ] **Step 3:** Implement `plans.rs` (a `Mutex<HashMap<(String, &'static str, String), Level>>` plus a pending `Vec`) and the two default trait methods.
- [ ] **Step 4:** `cargo test -p gateway` → PASS; `cargo build` no new warnings.
- [ ] **Step 5:** Commit `feat(gateway): data plan model, observations registry and connector hooks`.

### Task 2: Alpaca plans and detection

**Files:**
- Modify: `crates/gateway/src/connectors/alpaca/mod.rs` (its `Connector` impl), `crates/gateway/src/connectors/alpaca/adapter.rs` (probe)

**Interfaces:**
- Consumes: Task 1 types.
- Produces: Alpaca `data_plans()` = `[Plan{id:"basic",label:"Basic (IEX)",grants:[(US_EQUITY_MICS, OtherMarket)]}, Plan{id:"algo_trader_plus",label:"Algo Trader Plus (SIP)",grants:[(US_EQUITY_MICS, Realtime)]}]` with `US_EQUITY_MICS` = the MICs in `md::products::ALPACA_MICS` (make it `pub(crate)`); `detect_plan` → `Some(..)`.
- Probe: `GET https://data.alpaca.markets/v2/stocks/SPY/quotes/latest?feed=sip` with the key headers the adapter already uses, under the credential-test timeout. Pure classifier `pub(crate) fn classify_sip_probe(status: u16, body: &str) -> Result<&'static str, String>`: 200 → `Ok("algo_trader_plus")`; 403 whose body mentions `subscription` → `Ok("basic")`; anything else → `Err(reason)`.

- [ ] **Step 1: Failing tests:** `sip_ok_is_algo_trader_plus` (200 → `algo_trader_plus`); `only_a_plan_refusal_means_basic` (403 + `{"message":"subscription does not permit querying recent SIP data"}` → `basic`; 401, 403 without "subscription", 500, and a timeout error → `Err`); `alpaca_declares_two_plans` (ids `basic`, `algo_trader_plus`; XNAS granted `OtherMarket` / `Realtime`).
- [ ] **Step 2:** `cargo test -p gateway alpaca` → FAIL.
- [ ] **Step 3:** Implement classifier, plans, and `detect_plan` (paper and live keys both use `data.alpaca.markets`).
- [ ] **Step 4:** `cargo test -p gateway` → PASS. Note in the report: the 403 body text is from Alpaca docs; the live check with a Basic key is owed.
- [ ] **Step 5:** Commit `feat(alpaca): declare data plans and detect SIP access`.

### Task 3: IBKR observations

**Files:**
- Modify: `crates/gateway/src/connectors/ibkr_tws/feed.rs` (quote session: `IbkrQuotes`, `Line`, `LineBook`), `src/reload.rs:298` (`sync_connection_feeds`: pass the IBKR connection code)

**Interfaces:**
- Consumes: Task 1 `observations().report`.
- Produces: `IbkrQuotes` gains the connection code (constructor parameter `connection: String`, set by `sync_connection_feeds` from the running IBKR connection). Pure `pub(crate) fn venue_levels(lines: &[(String /*venue*/, LineState)]) -> Vec<(String, Level, String)>` where `LineState` is `Live { delayed: bool }` or `Refused { code: i32 }`: per venue, any live non-delayed → `Realtime`; else any live delayed → `Delayed`; else all refused with 354 or 10168 → `None`; other refusals (10197 competing session, line limit) → no observation for that venue.
- The session calls `venue_levels` when a line's delayed flag or refusal changes and reports each result with product `"IBKR_TWS"`; a disconnect or 1101 reports nothing.

- [ ] **Step 1: Failing tests:** `venue_levels_take_the_best_line` (XNAS: one delayed + one realtime → Realtime; XCME: delayed only → Delayed; XEUR: refused 354 → None; ARCX: refused 10197 → absent); `one_observation_per_change` (a delayed line ticking 50 times → one report; switch to realtime → second report; reconnect → none).
- [ ] **Step 2:** `cargo test -p gateway ibkr_tws::feed` → FAIL.
- [ ] **Step 3:** Implement; venue per line from the held `InstrumentRef`'s `venue`.
- [ ] **Step 4:** `cargo test -p gateway` → PASS.
- [ ] **Step 5:** Commit `feat(ibkr): report per-venue market data entitlement from quote lines`.

### Task 4: Store, resolution, detection runs and API

**Files:**
- Create: `db/migrations/ods/oms/0082_CONNECTION_ENTITLEMENT.sql`, `src/data_plans.rs`, `src/data_plans_api.rs`
- Modify: `src/main.rs` (module, routes, boot task), `src/admin.rs` (broker Test also runs detect), `src/setup/database/migrate.rs` (migration count test), `docs/openapi.json`

**Interfaces:**
- Consumes: Tasks 1–3.
- Migration: `ALTER TABLE broker_connection ADD COLUMN data_plan TEXT NOT NULL DEFAULT 'auto'`; `CREATE TABLE connection_entitlement (connection_code TEXT NOT NULL REFERENCES broker_connection(code) ON DELETE CASCADE, product TEXT NOT NULL, venue TEXT NOT NULL, level TEXT NOT NULL CHECK (level IN ('realtime','delayed','other_market','none')), source TEXT NOT NULL CHECK (source IN ('detected','observed')), plan TEXT, reason TEXT NOT NULL, checked_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (connection_code, product, venue, source))`.
- Produces in `data_plans.rs`:
  - `pub struct Evidence { pub level: Level, pub source: Source, pub plan: Option<String>, pub reason: String, pub at: DateTime<Utc> }`, `pub enum Source { Detected, Observed, Manual }`.
  - `pub fn resolve(setting: &str, plans: &[Plan], venue: &str, evidence: &[Evidence]) -> Option<Evidence>`: setting ≠ `auto` → that plan's grant for `venue` as `Source::Manual` (None if the plan grants nothing there); `auto` → the newest evidence; none → `None` (= unknown).
  - `pub async fn record_detected(pool, connection, product, d: &Detected) -> sqlx::Result<()>` (replaces that connection's detected rows), `pub async fn record_observed(pool, o: &Observation)`, `pub async fn entitlement(pool, product, venue) -> sqlx::Result<Option<Evidence>>` (best level across connections), `pub async fn run_detect(state, connection) -> Result<Detected, String>`.
  - Boot task: drain `observations()` every 5 s into `record_observed`; run `run_detect` for every `auto` connection whose connector detects, at boot, after a connection reload (`/admin/connections/reload` path), and every 24 h.
  - `data_plan` lives on `broker_connection` only: feed connections (Databento) get it with the Databento wave.
- API (`data_plans_api.rs`, admin only): `GET /admin/broker-connections/{code}/data-plan` → `{ setting, plans: [{id,label}], can_detect, resolved: [{product, venue, level, source, plan, reason, checked_at}] }`; `PUT .../data-plan` `{ plan: "auto" | <plan id> }` (422 for an unknown id); `POST .../data-plan/check` → runs detect, returns the GET body (409 when the connector cannot detect).
- Broker **Test** (`admin::test_broker_connection_credentials`): after a passing verify, run detect when supported and include `plan: { id, label } | null` and `plan_error: string | null` in the response.

- [ ] **Step 1: Failing tests** (pure, `data_plans.rs`): `unknown_changes_nothing` (auto, no evidence → None); `newest_evidence_wins` (observed newer than detected → observed); `manual_beats_newer_evidence` (setting `basic` with newer observed Realtime → OtherMarket, Source::Manual). DB tests (`#[ignore]`): `detected_rows_replace_and_cascade` (record twice → one row set; delete the connection → rows gone); `best_level_across_connections` (paper Delayed + live Realtime → Realtime). API: `unknown_plan_is_refused` (422), `check_without_detect_is_409`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement migration, module, API, Test hook, boot task; regenerate `docs/openapi.json` with `oms openapi`.
- [ ] **Step 4:** `cargo test --workspace` PASS; ignored suites `data_plans` on a throwaway Postgres (`oms database init` against it first) PASS.
- [ ] **Step 5:** Commit `feat(market-data): store and resolve connection data plans`.

### Task 5: Board reads entitlements

**Files:**
- Modify: `src/venue_sources_api.rs` (`StatusInputs`, `status_of`, row building, `VenueProduct`)

**Interfaces:**
- Consumes: Task 4 `entitlement(pool, product, venue)`.
- `StatusInputs` gains `entitlement: Option<Level>`; `status_of` order: if entitlement is `OtherMarket` → `different_market`; `None` → `not_subscribed` (note: the evidence reason); `Delayed` with no quote yet → `delayed`; otherwise today's rules. The row's displayed `kind` follows the entitlement (`OtherMarket` → different market; `Realtime`/`Delayed` for a product whose static kind is different market → broker relay). Ranking and pricing unchanged.
- `VenueProduct` gains `plan: Option<PlanInfo>` with `PlanInfo { label: String, source: String, checked_at: DateTime<Utc> }`.

- [ ] **Step 1: Failing tests:** `entitlement_none_is_not_subscribed`, `other_market_entitlement_is_different_market`, `alpaca_with_sip_shows_as_relay` (ALPACA on XNAS with Realtime → kind broker_relay, status not_set_up with the listed-only note, rank unchanged), `no_entitlement_is_todays_status` (every existing `status_*` test still passes unchanged).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement; fetch entitlements once per board request (one query for all rows).
- [ ] **Step 4:** `cargo test --workspace` PASS; ignored `venue_sources` suites PASS on the throwaway DB; regenerate `docs/openapi.json`.
- [ ] **Step 5:** Commit `feat(market-data): data feeds board shows entitlements`.

### Task 6: UI and docs

**Files:**
- Modify: `clients/web/src/components/CredentialsPanel.tsx` (broker connections), `clients/web/src/pages/admin/DataFeeds.tsx` (Details), `clients/web/src/api/types.ts`, `clients/web/src/api/hooks.ts`
- Create: `clients/web/src/dataPlans.ts`, `clients/web/src/dataPlans.test.ts`
- Docs: `docs-site/src/content/docs/integrations/alpaca.md`, `docs-site/src/content/docs/integrations/interactive-brokers.md`, `docs-site/src/content/docs/concepts/market-data.md`

**Interfaces:**
- Consumes: Task 4 API, Task 5 `VenueProduct.plan`.
- `dataPlans.ts`: `planLine(p: { label: string; source: string; checked_at: string }, now: Date): string` → `"Algo Trader Plus · detected 2 min ago"` (reuse `age` from `venueSources.ts`; source words: detected / observed / set manually).
- Drawer section **Data plan**: shadcn `Select` with "Auto (detect)" (only when `can_detect`) and the connector's plans; resolved lines per venue via `planLine`; **Re-check** button when `can_detect`; errors inline. Test result shows the detected plan or `plan_error`.
- Details panel: `Plan: <planLine>` when `p.plan` is set.

- [ ] **Step 1: Failing tests** in `dataPlans.test.ts`: `planLine` for detected/observed/manual and ages (12 s, 5 min, 3 h).
- [ ] **Step 2:** `npm --prefix clients/web test` → FAIL.
- [ ] **Step 3:** Implement helpers and UI; docs: Alpaca page "Data plan" section (Basic = IEX, different market; Algo Trader Plus = SIP, detected on Test), IBKR page (entitlement observed from quote lines), market-data concept page (how the board uses plans; Auto vs manual).
- [ ] **Step 4:** `npm --prefix clients/web test`, `npx tsc -b --noEmit` (in `clients/web`), `npm --prefix clients/web run build`, `npm --prefix docs-site run check` → PASS.
- [ ] **Step 5:** Commit `feat(web): data plan in the connection drawer and the data feeds board`.
