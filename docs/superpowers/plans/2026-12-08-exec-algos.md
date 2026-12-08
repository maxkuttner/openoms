# Execution Algorithms (TWAP, VWAP, POV) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Send one parent order with an algo (TWAP, VWAP or POV). A supervised scheduler cuts it into child limit orders over time, exactly once per slice. The parent shows progress, average price and slippage against the arrival price. Web ticket section, blotter grouping and a docs page.

**Architecture:** The parent is a local order in status `armed` with an `algo_order` row. Children are normal orders (same portfolio and account) with `parent_order_id` and `contingency = 'algo'`. The scheduler (`algos::run`, supervised like `stop_watch`) reads running algos from the database. Each pass computes a target quantity from the clock and the volume data (pure functions), then places the missing slice. A slice claims a row in `algo_slice` and uses a deterministic order id, so it goes out once. The parent is gated at placement for the full size. Each child is gated again with `Phase::Trigger` (never holds), leaving out the parent's exposure. Fills book on the children as usual. The parent's `cum_qty` and `avg_px` are the sum and the weighted average of its children.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, utoipa), React + TS with shadcn/ui, Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-08-exec-algos-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- Never use the `.env` database. `#[ignore]` DB tests run only with `OMS_TEST_DATABASE_URL` set to a throwaway Postgres (`docker run -d --rm -p 5433:5432 --shm-size=1g -e POSTGRES_PASSWORD=pw postgres:16`), always with `-- --ignored --skip real_docker` (real_docker deletes `oms-postgres`/`oms-pgdata`). Every test pool comes from `strategies::test_support::dev_pool`.
- The schedule maths (`algos::schedule`) is pure: no I/O, no clock argument hidden inside. The clock and the data come in as arguments.
- A slice goes out once. The claim row `algo_slice (order_id, seq)` and the order id `uuid_v5(parent, seq)` are the lock. The parent row is taken `FOR UPDATE` and its status is checked again before a child is sent.
- A child is always gated with `risk_gate` (`Phase::Trigger`, `exclude_order = parent`). Never call `compliance::evaluate` directly (the test `only_risk_gate_calls_compliance_evaluate` stays green).
- Quantity compare uses a `1e-9` bound. Slices round down to the lot (`instrument.lot_size`, else 1e-8).
- Oms-schema tables are unprefixed, in `db/migrations/ods/oms/`. Next free number: `0095` (last is `0094`). The test in `src/setup/database/assets.rs` (`migrations(&TARGETS[1]).len()`) goes from `95` to `96`. `public` needs none.
- Code comments: short, plain, ASD-STE100 style. Simple code. UI: shadcn/ui and the app theme only.
- Single user, prerelease: no compat shims. Public repo: no references to the user's servers.
- Commit per task, conventional commits. After the last task run `graft build`.

## Review Focus

1. A slice sent twice or never (two passes, two processes, a restart between the claim and the send, a cancelled child leaving a gap). -> Task 5 `two_passes_send_one_child`, `restart_after_claim_does_not_resend`; Task 7 `a_cancelled_child_is_refilled_by_the_next_slice`, `restart_continues_the_schedule`.
2. A child that bypasses a gate, or a parent that is gated for the wrong size (full size at placement; children never held; the parent's own exposure counted twice). -> Task 4 `parent_gated_for_full_quantity`, `held_parent_starts_on_approval`; Task 5 `child_refused_by_risk_is_not_sent`, `child_gate_leaves_out_the_parent`, `three_refusals_cancel_the_algo`.
3. Cancel, kill or end of window racing a slice (a child sent after the parent is cancelled, a child left open at a venue). -> Task 5 `cancel_racing_a_slice_sends_nothing`; Task 8 `cancel_parent_cancels_open_children`, `kill_cancels_parent_and_children`; Task 7 `end_of_window_leaves_the_rest_unfilled`.
4. Wrong schedule maths (TWAP/VWAP/POV targets, lot rounding, a slice above the leaves quantity, price cap on the touch). -> Task 1 tests.
5. Wrong progress, average price or slippage (a sum that is not weighted, a slippage sign for a sell). -> Task 6 `parent_avg_px_is_quantity_weighted`, `slippage_sign_for_a_sell`.
6. POV or VWAP on a listing with no volume (NULL volume, no trade stream, too little history). -> Task 3 `pov_refused_without_volume`, `vwap_falls_back_to_the_default_curve`; Task 7 `pov_stalls_without_volume_and_alerts_once`.

---

### Task 1: Pure schedule maths

**Files:**
- Create: `src/algos/mod.rs`, `src/algos/schedule.rs`
- Modify: `src/main.rs` (`mod algos;`)

**Interfaces:**
- Produces (`algos::schedule`):
  - `pub enum Kind { Twap, Vwap, Pov }` with `as_str()` and `parse(&str) -> Option<Kind>` (`twap`, `vwap`, `pov`)
  - `pub const MIN_SLICE_SECS: i64 = 10; pub const DEFAULT_SLICE_SECS: i64 = 60; pub const MAX_WINDOW_HOURS: i64 = 24;`
  - `pub fn twap_target(qty: f64, start: DateTime<Utc>, end: DateTime<Utc>, now: DateTime<Utc>) -> f64`: `qty * clamp((now - start) / (end - start), 0, 1)`.
  - `pub struct Curve { pub buckets: Vec<f64> }`: shares of the session in 5-minute buckets, summing to 1. `pub fn share(&self, session_start: DateTime<Utc>, from: DateTime<Utc>, to: DateTime<Utc>) -> f64` (the part of the curve between two instants, linear inside a bucket, 0 outside the session).
  - `pub fn default_curve(session_minutes: usize, round_the_clock: bool) -> Curve`: flat for `round_the_clock`, else a U shape (weight at bucket `i` of `n` = `1 + 2 * (2*|i/n - 0.5|)^3`, normalised).
  - `pub fn vwap_target(qty: f64, curve: &Curve, session_start: DateTime<Utc>, start: DateTime<Utc>, now: DateTime<Utc>, end: DateTime<Utc>) -> f64`: `qty * share(start..now) / share(start..end)` (the curve restricted to the window; falls back to TWAP if the window share is 0).
  - `pub fn pov_target(participation: f64, market_volume_since_start: f64) -> f64`
  - `pub fn slice_qty(target_cum: f64, done_or_working: f64, leaves: f64, lot: Option<f64>, min_slice: f64) -> f64`: `min(target_cum - done_or_working, leaves)` rounded **down** to the lot. Returns 0 if the result is below `min_slice`.
  - `pub fn pov_spike_cap(participation: f64, last_minute_volume: f64) -> f64`: `participation * last_minute_volume * 2`.
  - `pub fn child_price(side: OrderSide, bid: f64, ask: f64, cap: Option<f64>) -> Option<f64>`: buy at `ask`, sell at `bid`. With a cap (the parent limit), a buy whose `ask` is above the cap, or a sell whose `bid` is below it, returns `None` (the slice waits). `None` also for a one-sided or non-positive quote.
  - `pub fn slippage_bps(side: OrderSide, avg_px: f64, arrival_px: f64) -> Option<f64>`: `sign * (avg - arrival) / arrival * 10000`, `sign = +1` buy, `-1` sell. `None` when `arrival_px <= 0`.
  - `pub fn validate(kind: Kind, qty: f64, start: DateTime<Utc>, end: DateTime<Utc>, now: DateTime<Utc>, participation: Option<f64>, slice_secs: i64) -> Result<(), String>`: window `end > start`, `end > now`, at most 24 h, at least 2 slices (`end - start >= 2 * slice_secs`), `slice_secs >= 10`; POV needs `participation` in `(0, 0.5]`; TWAP and VWAP must not carry one.

- [ ] **Step 1: Write the failing tests** in `src/algos/schedule.rs` `mod tests`:
  - `twap_target_is_linear_and_clamped` (before start 0, middle half, after end all)
  - `default_curve_sums_to_one_and_is_u_shaped` (first and last bucket above the middle one; flat curve has equal buckets)
  - `curve_share_over_the_whole_session_is_one`
  - `vwap_target_follows_the_curve` (heavy first bucket: more than a half by the mid time)
  - `vwap_target_falls_back_to_twap_when_the_window_has_no_curve`
  - `pov_target_is_the_percent_of_volume`
  - `slice_qty_rounds_down_to_the_lot_and_caps_at_leaves` (lot 10, gap 47 gives 40; leaves 25 gives 20)
  - `slice_below_min_is_zero`
  - `child_price_buy_uses_ask_sell_uses_bid`
  - `child_price_waits_when_the_touch_is_beyond_the_cap` (buy ask 101 cap 100 gives None; sell bid 99 cap 100 gives None)
  - `child_price_needs_a_two_sided_quote`
  - `slippage_sign_for_a_sell` (sell at 99 against arrival 100 is +100 bps cost; buy at 101 is +100)
  - `validate_rules` (each error once: window, 24 h, fewer than 2 slices, POV without or with participation 0.6, TWAP with participation)

- [ ] **Step 2: Run, expect a compile failure** (module missing)
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms algos::schedule` -> FAIL.

- [ ] **Step 3: Implement** `schedule.rs`. Pure. `src/algos/mod.rs` declares `pub mod schedule;`.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(algos): pure schedule maths for TWAP, VWAP and POV`

---

### Task 2: Migration 0095 and the algo store

**Files:**
- Create: `db/migrations/ods/oms/0095_ALGO_ORDER.sql`, `src/algos/store.rs`
- Modify: `src/algos/mod.rs`, `src/setup/database/assets.rs` (count `95` -> `96`)

**Interfaces:**
- Migration produces:
  - `ALTER TABLE order_state DROP CONSTRAINT` of the `contingency` CHECK and add it again with `('bracket', 'oco', 'algo')` (find the constraint name in `0090_ORDER_CONTINGENCY.sql`'s table; use `ALTER TABLE ... DROP CONSTRAINT IF EXISTS order_state_contingency_check`).
  - `algo_order(order_id UUID PK -> order_state, kind TEXT NOT NULL CHECK (kind IN ('twap','vwap','pov')), start_at TIMESTAMPTZ NOT NULL, end_at TIMESTAMPTZ NOT NULL CHECK (end_at > start_at), slice_secs INTEGER NOT NULL DEFAULT 60 CHECK (slice_secs >= 10), participation DOUBLE PRECISION CHECK (participation > 0 AND participation <= 0.5), complete_at_end BOOLEAN NOT NULL DEFAULT false, price_cap NUMERIC, arrival_px DOUBLE PRECISION NOT NULL CHECK (arrival_px > 0), arrival_at TIMESTAMPTZ NOT NULL, curve_source TEXT CHECK (curve_source IN ('history','default')), state TEXT NOT NULL DEFAULT 'running' CHECK (state IN ('pending_approval','running','done','ended','canceled')), reason TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), CHECK ((kind = 'pov') = (participation IS NOT NULL)))`
  - `algo_slice(order_id UUID -> algo_order ON DELETE CASCADE, seq INTEGER NOT NULL, due_at TIMESTAMPTZ NOT NULL, qty DOUBLE PRECISION NOT NULL, price DOUBLE PRECISION, child_order_id UUID, refused TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (order_id, seq))`
  - a partial index `algo_order_running ON algo_order (state) WHERE state = 'running'`
- Produces (`algos::store`):
  - `pub enum State { PendingApproval, Running, Done, Ended, Canceled }` with `as_str()` / `parse`
  - `pub struct Algo { pub order_id: Uuid, pub kind: Kind, pub start_at, pub end_at: DateTime<Utc>, pub slice_secs: i64, pub participation: Option<f64>, pub complete_at_end: bool, pub price_cap: Option<f64>, pub arrival_px: f64, pub arrival_at: DateTime<Utc>, pub curve_source: Option<String>, pub state: State, pub reason: Option<String> }`
  - `pub async fn insert(conn: &mut PgConnection, a: &Algo) -> Result<(), sqlx::Error>`
  - `pub async fn load(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Algo>, sqlx::Error>`
  - `pub async fn running(pool: &PgPool) -> Result<Vec<Algo>, sqlx::Error>` (state `running`, `start_at <= now()` is **not** filtered here: the pass decides)
  - `pub async fn set_state(conn: &mut PgConnection, order_id: Uuid, state: State, reason: Option<&str>) -> Result<bool, sqlx::Error>` (only moves from `pending_approval` or `running`; returns whether a row changed)
  - `pub async fn claim_slice(conn: &mut PgConnection, order_id: Uuid, seq: i32, due_at: DateTime<Utc>, qty: f64, price: Option<f64>) -> Result<Option<Uuid>, sqlx::Error>`: inserts the row with `ON CONFLICT DO NOTHING`, returns `Some(child_id)` for the new claim and `None` if it existed. `child_id = Uuid::new_v5(&order_id, &seq.to_be_bytes())`.
  - `pub async fn refuse_slice(conn: &mut PgConnection, order_id: Uuid, seq: i32, reason: &str) -> Result<(), sqlx::Error>`
  - `pub async fn next_seq(conn: &mut PgConnection, order_id: Uuid) -> Result<i32, sqlx::Error>` (`max(seq) + 1`, from 1)
  - `pub async fn recent_refusals(conn: &mut PgConnection, order_id: Uuid, n: i64) -> Result<i64, sqlx::Error>` (how many of the last `n` slice rows have `refused` set)

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`) in `src/algos/store.rs`:
  - `algo_round_trips` (insert, load, same values)
  - `pov_needs_participation_and_others_must_not_have_it` (CHECK)
  - `claim_slice_is_once` (two claims for one seq give one `Some`)
  - `claim_slice_child_id_is_stable` (same parent and seq give the same id)
  - `set_state_only_moves_forward` (a `done` row stays `done`)
  - `a_child_may_carry_contingency_algo` (insert an `order_state` row with `contingency = 'algo'`; `'x'` still fails)
  - `deleting_nothing_orphans_slices` (FK to `algo_order`)
  - The `assets.rs` count test now expects `96`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms algos::store setup::database::assets -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement** the migration and `store.rs`. Update the count.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(algos): algo order and slice tables (migration 0095)`

---

### Task 3: Market data inputs (curve and volume)

**Files:**
- Create: `src/algos/volume.rs`
- Modify: `src/algos/mod.rs`

**Interfaces:**
- Produces (`algos::volume`):
  - `pub const HISTORY_SESSIONS: i64 = 20; pub const MIN_HISTORY_SESSIONS: usize = 5; pub const BUCKET_MINUTES: i64 = 5;`
  - `pub async fn curve(pool: &PgPool, instrument_id: i64, cal: &VenueCalendar, now: DateTime<Utc>) -> Result<(Curve, &'static str), sqlx::Error>`: reads `market_bar` volume (tier `1m` first; for a session with no `1m` rows, tier `1h`) over the last 20 sessions (`valuation::session_open_instant` / `session_close_instant`). For each bucket of the session, the median share across sessions that have volume. Fewer than 5 such sessions gives `default_curve(..)` and the source `"default"`, else `"history"`. A 24/7 venue uses UTC-day sessions.
  - `pub async fn market_volume(pool: &PgPool, live: &LiveBars, instrument_id: i64, since: DateTime<Utc>, now: DateTime<Utc>) -> Result<Option<f64>, sqlx::Error>`: the sum of `market_bar.volume` (tier `1m`) from `since`, plus `LiveBars::current(instrument_id)` when its minute is not stored yet. `None` when no row and no live bar has a volume (all NULL).
  - `pub async fn last_minute_volume(...)`: the volume of the last closed minute, `None` as above.
  - `pub async fn has_volume(pool: &PgPool, live: &LiveBars, instrument_id: i64, now: DateTime<Utc>) -> Result<bool, sqlx::Error>`: any non-NULL `1m` volume in the last 24 h, or a live bar with volume.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`, seeded `market_bar` rows via `bar_store::upsert`):
  - `curve_from_history_follows_the_seeded_shape` (10 sessions with all volume in the first bucket: the first bucket share is near 1; source `history`)
  - `vwap_falls_back_to_the_default_curve` (3 sessions: source `default`)
  - `curve_uses_the_median_so_one_odd_session_does_not_move_it`
  - `null_volume_bars_are_ignored` (a quote-only listing gives the default)
  - `market_volume_sums_stored_and_live_minutes`
  - `market_volume_is_none_when_all_volume_is_null`
  - `pov_refused_without_volume` (`has_volume` false for a listing with NULL volume only; true after one bar with volume)
  - `a_24_7_venue_uses_utc_day_sessions`

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms algos::volume -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Keep SQL in one place. Use `percentile_cont(0.5)` for the median, grouped by bucket.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(algos): volume curve and market volume from stored bars`

---

### Task 4: Placement of the parent

**Files:**
- Create: `src/algos/place.rs`
- Modify: `src/handlers.rs` (`SubmitOrderRequest.algo`, `AlgoRequest`), `src/order_entry.rs` (`submit_inner`, `Link`), `src/domain/orders/commands.rs`, `src/domain/orders/aggregate.rs`, `src/domain/orders/events.rs` (or where `StopArmed` lives), `src/approvals.rs` (approve starts a held algo), `src/alerts.rs` (`ALGO_INCOMPLETE`, `ALGO_STALLED`)

**Interfaces:**
- Produces (`handlers`): `pub struct AlgoRequest { pub kind: String, pub start_at: Option<DateTime<Utc>>, pub end_at: DateTime<Utc>, pub participation: Option<f64>, pub slice_secs: Option<i64>, pub complete_at_end: Option<bool> }` and `SubmitOrderRequest.algo: Option<AlgoRequest>` (`start_at` omitted means now).
- Produces (`domain::orders`): command `StartAlgo` and event `AlgoStarted { started_at }` (type `algo_started`), moving a `submitted` order to `Armed` exactly as `StopArmed` does, but with `synthetic = false`. An armed algo parent takes `RecordLegsFilled` (status after: `PartiallyFilled` or `Filled`) and `CancelOrder`.
- Produces (`order_entry`): `Link.algo: bool`. In `submit_inner`, an order with `req.algo` is a **parent**: the order is stored, gated for the **full quantity** with `Phase::Placement`, then armed (not sent to a venue). If the gate holds it, it is stored `pending_approval` with the `algo_order` row in state `pending_approval`; `approvals::approve` then arms it and moves the algo to `running` (and moves `start_at` to now when it is in the past, keeping the window length).
- Contract (`algos::place::check_and_arm`): the request is refused (422, plain message, nothing written) when:
  - the origin is FIX or a strategy;
  - the order type is not market or limit, or it has a stop, trail, contingency, `allocation` plan, or exits;
  - `schedule::validate` fails;
  - the kind is POV and `volume::has_volume` is false (message: `no volume data for this instrument`);
  - the mark is missing or has no price (`no price to measure slippage against`).
  The arrival price is the mid of the mark, else its last price. For VWAP the `curve_source` is set from `volume::curve`. The parent's limit price, if any, is stored in `price_cap`. `time_in_force` is stored as `gtc`. The `algo_order` row is written in the order transaction.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `order_entry` test helpers `request()`, `submit()`):
  - `a_twap_parent_is_stored_armed_with_its_algo_row` (status `armed`, `synthetic = false`, no venue call, events `order_submitted`, `algo_started`, `arrival_px` is the mid)
  - `parent_gated_for_full_quantity` (a size limit between one slice and the full size refuses the parent)
  - `held_parent_starts_on_approval` (approval threshold; the algo is `pending_approval`, then `running` after `approve`)
  - `a_limit_parent_stores_the_cap`
  - `algo_refused_for_stop_and_contingent_orders`
  - `algo_refused_with_an_allocation_plan`
  - `algo_refused_from_fix_and_strategy_origins`
  - `pov_refused_without_volume` (422, no rows)
  - `refused_algo_writes_nothing` (no order, no algo row)
  - `algo_refused_without_a_mark`
  - `window_rules_are_enforced` (past end, more than 24 h, one slice only)
  - Aggregate unit tests: `algo_start_marks_the_parent_armed_and_not_synthetic`, `armed_algo_parent_takes_legs_progress_and_cancel`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms order_entry algos::place domain::orders approvals -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Follow the synthetic stop path in `submit_inner` for the "stored, not sent" part. Check that no code path acts on an `armed`, non-synthetic order (the `stop_watch` query filters `synthetic`; check `reconciler.rs`, `expiry.rs`, `risk_watch.rs` and fix any that read `armed` alone).

- [ ] **Step 4: Run, expect pass** (same command), then `cargo test --bin oms boundary_tests` -> PASS.

- [ ] **Step 5: Commit** `feat(algos): algo parent orders, gated for the full size at placement`

---

### Task 5: Child placement

**Files:**
- Create: `src/algos/child.rs`
- Modify: `src/order_entry.rs` (expose an internal `send_child` that reuses the order insert, risk gate and venue send used by `trigger_stop`), `src/algos/mod.rs`

**Interfaces:**
- Produces (`algos::child`):
  - `pub enum Sent { Sent(Uuid), Refused(String), AlreadySent, ParentGone, NoAdapter }`
  - `pub async fn place_slice(state: &AppState, parent: Uuid, seq: i32, due_at: DateTime<Utc>, qty: f64, price: Option<f64>) -> Result<Sent, ApiError>`:
    1. Read what needs another connection (instrument, account route, mapping, adapter), as `trigger_stop` does. No adapter: `NoAdapter`, nothing claimed.
    2. Begin a transaction. Take the parent row `FOR UPDATE`. If its status is not `armed` or `partially_filled`, or the algo is not `running`, return `ParentGone`.
    3. `store::claim_slice`. `None` means `AlreadySent`.
    4. Gate with `risk_gate(Phase::Trigger, exclude_order = Some(parent))`, as the parent's principal. On a refusal: `store::refuse_slice`, commit, return `Refused(reason)`. The child is not stored.
    5. Insert the child (`Link { parent: Some(parent), contingency: Some("algo") }`, limit order, GTC, same portfolio, account and instrument as the parent, `client_order_id = "{parent}-s{seq}"`) with the claim's child id, then send it to the venue as any routed order.
    6. A send that fails with a clear refusal cancels the child with the reason and counts as a refusal. An unconfirmed send follows the `trigger_stop` rule: the child stays `submitted`, one alert (`ORDER_NOT_SENT`).
  - A claim row stays after a crash between steps 3 and 5 (the transaction rolls back, so the claim goes too: the claim and the child insert are one transaction). A crash after the venue send but before commit leaves a venue order with no row. This is the same window that `trigger_stop` has, and the reconciler adopts it as an observed order. State this in a comment.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`, a fake venue adapter as in `stop_watch` tests):
  - `a_slice_becomes_a_limit_child_of_the_parent` (parent id, contingency `algo`, side, price, GTC, same portfolio and account)
  - `two_passes_send_one_child` (two concurrent `place_slice` for one seq: one `Sent`, one `AlreadySent`, one venue call)
  - `restart_after_claim_does_not_resend` (a new `AppState` from the same pool, same seq: `AlreadySent`)
  - `child_refused_by_risk_is_not_sent` (a limit breach: `Refused`, no order row, `algo_slice.refused` set)
  - `child_gate_leaves_out_the_parent` (a limit that fits one slice but not slice plus the armed parent: the child passes)
  - `child_is_never_held_for_approval`
  - `halted_portfolio_refuses_the_child_with_the_reason`
  - `three_refusals_cancel_the_algo` (the counting lives in Task 7; here `recent_refusals` is read)
  - `cancel_racing_a_slice_sends_nothing` (parent cancelled first: `ParentGone`, no claim row, no venue call)
  - `no_adapter_claims_nothing`

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms algos::child -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Share code with `trigger_stop` by extracting the common part (route lookup, instrument facts, send and confirm handling) into one helper in `order_entry.rs`. Do not copy it.

- [ ] **Step 4: Run, expect pass** (same command). Also `cargo test --bin oms stop_watch` -> PASS (the extract must not change stops).

- [ ] **Step 5: Commit** `feat(algos): place each slice once as a gated child order`

---

### Task 6: Parent progress and views

**Files:**
- Create: `src/algos/view.rs`
- Modify: `src/ingest/apply.rs` (`progress_parent`), `src/handlers.rs` (order view: `algo` block), `src/main.rs` (OpenAPI schema), `docs/openapi.json` (regenerate as the repo does)

**Interfaces:**
- `ingest::apply::progress_parent`: for a child with `contingency = 'algo'`, call `algos::view::progress(tx, parent)` instead of the roll rule. It sums `cum_qty` over the children and sets the parent's `avg_px` to `sum(cum * avg_px) / sum(cum)`, then writes `RecordLegsFilled` as rolls do (same transaction, same version retry). A child cancelled with a fill keeps its fill in the sum. When the sum reaches the parent quantity the parent is `filled`.
- Produces (`algos::view`):
  - `pub struct AlgoView { pub kind: String, pub state: String, pub start_at, pub end_at: DateTime<Utc>, pub slice_secs: i64, pub participation: Option<f64>, pub complete_at_end: bool, pub arrival_px: f64, pub curve_source: Option<String>, pub progress: f64, pub filled_qty: f64, pub working_qty: f64, pub avg_px: Option<f64>, pub slippage_bps: Option<f64>, pub slices_sent: i64, pub reason: Option<String> }` (`progress` is `cum_qty / original_qty`, 0 to 1; `working_qty` is the leaves of open children)
  - `pub async fn load(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<AlgoView>, sqlx::Error>`
  - `pub async fn load_many(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, AlgoView>, sqlx::Error>`: one query for the order list.
- The order view (`GET /orders/{id}` and the list) gains `algo: Option<AlgoView>`. Children keep `parent_order_id`.

- [ ] **Step 1: Write the failing tests**
  - Pure: `slippage_bps` already in Task 1.
  - DB (`#[ignore]`) in `src/ingest/apply_tests.rs` or `src/algos/view.rs`: `parent_cum_qty_is_the_sum_of_the_children`, `parent_avg_px_is_quantity_weighted` (children 4 at 100 and 6 at 101: 100.6), `parent_is_filled_when_the_children_fill_it`, `a_roll_parent_still_uses_the_minimum_rule` (the roll tests stay green), `a_cancelled_child_keeps_its_fill_in_the_parent`, `progress_is_idempotent_for_a_repeated_fill`, `a_leg_fill_locks_the_parent_before_its_child` (the lock order of the existing test for rolls holds).
  - `algo_view_shows_progress_arrival_and_slippage` (buy filled at 101 against arrival 100: `slippage_bps` is 100), `slippage_sign_for_a_sell` (view level), `order_list_returns_the_algo_block_for_parents_only`, `a_child_view_names_its_parent`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms algos::view ingest -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Regenerate `docs/openapi.json` the way the repo does (see the existing test that compares it).

- [ ] **Step 4: Run, expect pass** (same command), then `cargo test --bin oms` -> PASS.

- [ ] **Step 5: Commit** `feat(algos): parent progress, average price and slippage`

---

### Task 7: The scheduler

**Files:**
- Create: `src/algos/run.rs`
- Modify: `src/algos/mod.rs`, `src/event_bus.rs` (`algo_poke`), `src/main.rs` (spawn next to `stop_watch::supervise`), `src/alerts.rs`

**Interfaces:**
- Produces (`algos::run`):
  - `pub async fn supervise(state: AppState, poke: Poke)` and `pub async fn run(state: AppState, poke: Poke)`: same shape as `stop_watch` (pass at once, wait for a poke or 5 s, debounce 1 s).
  - `pub async fn pass(state: &AppState, now: DateTime<Utc>) -> Result<usize, sqlx::Error>`: for each running algo, in parent id order:
    1. Not started (`now < start_at`): skip. Parent no longer `armed` or `partially_filled`: set the algo state from the parent (`filled` gives `done`, `canceled` gives `canceled`) and skip.
    2. `now >= end_at`: cancel the open child (venue cancel as `cancel_one` does). Then, if the parent is not filled: with `complete_at_end`, send one market child for the rest through `place_slice` (market, `price = None`); otherwise cancel the parent with the reason `algo ended with {n} unfilled`, set the state `ended`, and raise one `ALGO_INCOMPLETE` alert. Filled gives `done`.
    3. Venue closed (calendar; 24/7 is always open): skip.
    4. Otherwise: if a slice is due (the last slice row is older than `slice_secs`), cancel the open child first (its quantity re-enters through the catch-up rule), compute `target_cum` (`twap_target` / `vwap_target` / `pov_target`, with `volume::curve` and `volume::market_volume`), `done_or_working` (filled plus open child leaves), `slice_qty`, and `child_price` from a fresh two-sided mark (older than 10 s counts as none; no mark: skip and note). POV: also cap by `pov_spike_cap`. A `Some(price)` and a slice above zero calls `place_slice` with `seq = next_seq`.
    5. `Refused`: if `recent_refusals(.., 3) == 3`, cancel the algo with the last reason and raise `ALGO_STALLED`. POV with no volume for 5 minutes: skip and raise `ALGO_STALLED` once. A later pass with volume carries on.
  - Returns how many children it sent. The pass reads everything from the database and the clock argument, so a test sets the time.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`, fake venue, marks set in `MarkStore`, `LiveBars` seeded):
  - `twap_sends_equal_slices_over_the_window` (10 minutes, 60 s: after each tick the sent quantity is the linear target; total equals the parent at the end)
  - `a_pass_before_start_sends_nothing`
  - `a_pass_between_slices_sends_nothing` (the slice interval is respected)
  - `vwap_front_loads_a_front_heavy_curve`
  - `pov_follows_market_volume` (volume 1000 at 10 percent: target 100; the spike cap holds back a burst)
  - `pov_stalls_without_volume_and_alerts_once` (two passes, one alert; volume returns, a slice goes out)
  - `a_cancelled_child_is_refilled_by_the_next_slice`
  - `an_open_child_is_cancelled_when_the_next_slice_is_due`
  - `a_slice_waits_when_the_touch_is_beyond_the_parent_limit`
  - `a_stale_or_one_sided_mark_sends_nothing`
  - `a_closed_venue_sends_nothing_then_catches_up` (a closed hour in the window; the pass after reopen sends the gap; a 24/7 listing never waits)
  - `end_of_window_leaves_the_rest_unfilled` (parent `canceled` with the reason, state `ended`, one `ALGO_INCOMPLETE`)
  - `end_of_window_completes_with_a_market_child_when_asked`
  - `a_filled_parent_ends_the_algo_as_done`
  - `restart_continues_the_schedule` (a new `AppState` from the same pool: the next pass sends the next slice only, no repeat)
  - `three_refusals_cancel_the_algo_and_alert`
  - `a_panic_in_run_restarts_the_task` (as the `stop_watch` supervise test, if it has one; else a unit test that `supervise` loops)

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms algos::run -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Poke the scheduler on placement, approval and a child's terminal state (a missed poke only delays by 5 s). Constants at the top of the file: `TICK = 5 s`, `DEBOUNCE = 1 s`, `MARK_MAX_AGE = 10 s`, `POV_STALL = 5 min`, `MAX_REFUSALS = 3`.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(algos): supervised scheduler that works a parent over its window`

---

### Task 8: Cancel and kill

**Files:**
- Modify: `src/order_entry.rs` (`cancel_one`), `src/risk_kill.rs` (`open_orders`, only if the tests show a gap), `src/handlers.rs` (amend refused)

**Interfaces:**
- `cancel_one` on an algo parent: take the group lock (`lock_group`), set the algo `canceled` with the reason, cancel the parent locally, cancel each unrouted child locally in the same transaction (the existing leg loop does this), then for each child that is at a venue (`external_order_id` set) request the venue cancel through `cancel_one` on the child. A venue error on a child is logged and reported, and does not undo the parent's cancel. `cancel_one` on a child is allowed (its `contingency` is `algo`) and does not stop the algo.
- Kill: `open_orders` already lists a parent (no `parent_order_id`) and an algo child (has `contingency`). The kill cancels both. The order of the kill report does not matter because the scheduler skips a parent that is not `armed` or `partially_filled`.
- Amend of an algo parent or child answers 422 `algo orders cannot be amended` (find the amend handler; if the order has an `algo_order` row or `contingency = 'algo'`).

- [ ] **Step 1: Write the failing tests**
  - `cancel_parent_cancels_open_children` (one unrouted child and one routed child: both cancelled, the routed one with a venue request)
  - `cancel_parent_stops_the_schedule` (a pass after the cancel sends nothing)
  - `cancel_a_partial_parent_keeps_its_fills` (parent `canceled`, `cum_qty` kept, positions kept)
  - `cancelling_one_child_does_not_stop_the_algo` (the next slice covers the gap)
  - `kill_cancels_parent_and_children` (principal kill and portfolio kill; the venue gets one cancel per routed child)
  - `kill_racing_a_slice_never_sends_after_the_kill` (as the stop race tests)
  - `kill_all_cancels_an_algo_once`
  - `amend_is_refused_for_algo_orders`
  - `a_child_filling_after_the_parent_cancel_still_books` (late fill: position and parent `cum_qty` move; the parent stays `canceled`)

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms order_entry risk_kill algos -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** For the late-fill case: `RecordLegsFilled` on a `canceled` parent must not reopen it. Check the aggregate; if it rejects, write the sum on the row only (no status change) and cover it with the last test.

- [ ] **Step 4: Run, expect pass** (same command), then `cargo test --bin oms` -> PASS.

- [ ] **Step 5: Commit** `feat(algos): cancel and kill stop the schedule and the working children`

---

### Task 9: Web ticket and blotter

**Files:**
- Create: `clients/web/src/components/trading/AlgoSection.tsx`, `clients/web/src/algos.ts`, `clients/web/src/algos.test.ts`
- Modify: `clients/web/src/components/trading/OrderTicket.tsx`, `clients/web/src/components/trading/TradeBlotter.tsx`, `clients/web/src/api/types.ts`, `clients/web/src/api/submitOrder.ts`, `clients/web/src/components/trading/advanced.ts` (disable rules)

**Interfaces:**
- `algos.ts` (pure): `ALGO_KINDS`, `algoBody(form) -> AlgoRequest | null`, `algoErrors(form, now) -> string[]` (same rules as `schedule::validate`: window order, at most 24 h, at least 2 slices, POV percent in (0, 50], participation only for POV), `groupChildren(rows) -> rows with children under their parent`, `progressLabel(view) -> string` (`"40% · 4 of 10"`), `slippageLabel(bps) -> string` (`"+12.5 bps"`, empty when unknown).
- `AlgoSection.tsx` (shadcn only): an "Algo" select (None, TWAP, VWAP, POV), start (now or a time), end time (or a duration quick pick: 15 m, 1 h, end of day), slice interval (default 60 s), participation percent (POV only), a "complete at end" checkbox, and one line that says what happens at the end. The section is hidden for stop, trailing and contingent orders and for a block plan, and those controls hide when an algo is chosen (the same rule as the server). It shows the `curve_source` note for VWAP after submit.
- `TradeBlotter.tsx`: the parent row has an expand control, a progress bar (shadcn `Progress`), avg price, and a slippage cell. Children show under the parent (indented, same columns). The detail sheet shows kind, window, arrival price, slippage, slices sent, state and reason. A parent row shows "working" instead of "armed". Cancel on a parent says it cancels the children.

- [ ] **Step 1: Write the failing tests** in `clients/web/src/algos.test.ts`:
  - `algoBody_builds_the_request_for_each_kind`
  - `algoBody_is_null_for_none`
  - `algoErrors_match_the_server_rules` (one case per rule)
  - `pov_percent_is_sent_as_a_fraction` (10 is 0.1)
  - `groupChildren_nests_children_under_their_parent_and_keeps_orphans`
  - `progressLabel_and_slippageLabel`
  - `algo_is_not_offered_for_stop_trailing_or_block_orders`

- [ ] **Step 2: Run, expect fail**
  `cd clients/web && npm test -- algos` -> FAIL.

- [ ] **Step 3: Implement.** Use the existing `AllocationPlan.tsx` and `bookGrouping`-style split of pure logic and component. Refresh `api/types.ts` from the OpenAPI file.

- [ ] **Step 4: Run, expect pass** (same command), then `npm test` and `npm run build` in `clients/web` -> PASS. Check the ticket and blotter in a browser against a local OMS with a fake venue (not the real one).

- [ ] **Step 5: Commit** `feat(web): algo section in the ticket and parent rows with children in the blotter`

---

### Task 10: Docs

**Files:**
- Create: `docs-site/src/content/docs/trade/algos.md`
- Modify: `docs-site/astro.config.mjs` (add `trade/algos` after `trade/allocations`), `docs-site/src/content/docs/trade/order-entry.md` (link), `docs-site/src/content/docs/trade/api.md` (the `algo` field and the `algo` block), `docs-site/src/content/docs/trade/risk-and-kill.md` (kill and algos), `docs-site/src/content/docs/changelog.md`, `docs/contributing/architecture.md`

**Contents of `algos.md`:**
- What an algo is, and the three kinds with one example each (TWAP 10 000 over 2 h, VWAP, POV 10 percent).
- How a parent and its children work: the parent is local and holds no position, children are normal limit orders at the touch, capped by the parent limit.
- The catch-up rule in plain words, the minimum slice, the lot.
- VWAP curve: stored volume history of the last 20 sessions, else the built-in U-shaped curve. Say that the default is an approximation.
- POV: needs volume data. What happens with no volume (refused at placement; stalls with an alert when running).
- Checks: the parent for the full size at placement, approval holds the start; each child for hard limits, halt and kill state, never held.
- End of the window: unfilled by default, `complete_at_end`, the alert.
- Arrival price, progress, average price and slippage (the sign rule).
- Trading hours, cancel, kill, no amend. What is not supported (FIX, stops, blocks, strategies).
- The API fields.

- [ ] **Step 1: Write the docs.** Plain language, short sentences, same style as `allocations.md`.
- [ ] **Step 2: Build the site** `cd docs-site && npm run build` -> PASS (no broken links).
- [ ] **Step 3: Update the changelog and the architecture note** (the scheduler, the tables, the `contingency = 'algo'` link).
- [ ] **Step 4: Run `graft build`** and `cargo test --bin oms` -> PASS.
- [ ] **Step 5: Commit** `docs(algos): execution algorithms page and architecture notes`
