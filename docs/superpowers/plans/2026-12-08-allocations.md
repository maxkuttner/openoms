# Block Orders and Allocations Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Trade one block order, then split its fills across several portfolios at one average price, with positions and P&L booked per portfolio, fees split pro-rata, an allocation report (JSON and CSV), a web ticket option and a docs page.

**Architecture:** A block is a normal order in a normal (staging) portfolio. A plan row (`allocation_plan` and legs) marks it. Each child's planned share is checked at placement through `risk_gate`. When the block is terminal, a sweep splits the cumulative filled quantity once, at the final `avg_px`, with exact integer rounding, and moves it with the existing `positions::persist_transfer`. Fees split with the same rounding. No new order path, no fill event on a child.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, utoipa), React + TS with shadcn/ui, Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-08-allocations-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- Never use the `.env` database. `#[ignore]` DB tests run only with `OMS_TEST_DATABASE_URL` set to a throwaway Postgres (`docker run -d --rm -p 5433:5432 --shm-size=1g -e POSTGRES_PASSWORD=pw postgres:16`), always with `-- --ignored --skip real_docker` (real_docker deletes `oms-postgres`/`oms-pgdata`). Every test pool comes from `strategies::test_support::dev_pool`.
- Quantity maths in the split is integer (1e-8 units). No float sum is compared to a total, except in tests with a `1e-9` bound.
- `allocations::apply` is the only caller of `positions::persist_transfer`. No child ever gets a fill event.
- A block is allocated once. The plan row (`status = 'pending'`, taken `FOR UPDATE`) is the lock.
- Placement checks each child through `risk_gate`. Allocation time adds no new check.
- Oms-schema tables are unprefixed, in `db/migrations/ods/oms/`. Next free number: `0094` (last is `0093`). The test in `src/setup/database/assets.rs` (`migrations(&TARGETS[1]).len()`) goes from `94` to `95`. `public` needs none.
- Code comments: short, plain, ASD-STE100 style. UI: shadcn/ui and the app theme only.
- Single user, prerelease: no compat shims. Public repo: no references to the user's servers.
- Commit per task, conventional commits. After the last task run `graft build`.

## Review Focus

1. Allocations that do not sum to the filled quantity (rounding, lot step, sub-lot rest, zero legs, partial fill of a fixed plan). -> Task 1 `split_qty_sums_to_total_for_random_inputs`, `sub_lot_rest_goes_to_the_residual_leg`, `fixed_plan_part_fill_uses_the_weights`; Task 4 `allocated_rows_sum_to_cum_qty`.
2. A fill booked twice (on the block and on a child), or a block allocated twice (two sweeps, a retry, a restart). -> Task 3 `a_child_gets_no_fill_event`; Task 4 `two_sweeps_allocate_once`, `finalize_is_idempotent_after_restart`.
3. A child that bypasses its own risk, compliance or access (restricted instrument, halted portfolio, approval threshold, no `orders_create`). -> Task 5 `block_refused_when_a_child_is_restricted`, `block_refused_when_a_child_would_be_held`, `block_refused_when_a_child_is_halted`, `block_needs_orders_create_on_every_child`; Task 3 `manual_allocation_needs_orders_create_on_targets`.
4. Average price drift (a target allocated before the last fill, rounding that moves the price, a late fee after allocation). -> Task 3 `manual_allocation_refused_while_the_order_works`; Task 4 `every_child_books_at_the_final_avg_px`, `staging_book_ends_flat_with_no_realized_pnl`, `late_fee_after_allocation_is_split_once`.
5. Kill or cancel mid-allocation (a child killed while the block works, cancel with a partial fill, a failed allocation). -> Task 6 `killing_a_child_cancels_the_block_and_allocates_the_part`; Task 4 `cancel_with_partial_fill_allocates_the_part`, `cancel_with_no_fill_is_done_with_no_rows`, `failed_allocation_books_nothing_and_alerts`.

---

### Task 1: Pure split rules

**Files:**
- Create: `src/allocations/mod.rs`, `src/allocations/split.rs`
- Modify: `src/main.rs` (`mod allocations;`)

**Interfaces:**
- Produces (`allocations::split`):
  - `pub const UNIT: f64 = 1e-8;`
  - `pub fn to_units(q: f64) -> i128` and `pub fn from_units(u: i128) -> f64` (round to the nearest 1e-8)
  - `pub struct Leg { pub portfolio_id: Uuid, pub weight: f64, pub residual: bool }`
  - `pub enum Mode { Fixed, Percent, Weight }` with `as_str(&self) -> &'static str` and `parse(&str) -> Option<Mode>` (`fixed`, `percent`, `weight`)
  - `pub fn split_qty(total: f64, lot: Option<f64>, legs: &[Leg]) -> Vec<f64>`: same length and order as `legs`. Each leg gets `floor(total_lots * w / sum_w)` lots. The leftover lots go one each to the largest remainders (a tie goes to the earlier leg). A part of a lot that is left over goes to the residual leg (the leg with `residual`, else index 0). The sum of the result equals `total` exactly, in units.
  - `pub fn split_fee(total: f64, qtys: &[f64], residual: usize) -> Vec<f64>`: shares weighted by `qtys`, same largest-remainder rule at 1e-8, the rest to index `residual`. The sum equals `total`.
  - `pub enum PlanError { NoLegs, DuplicatePortfolio, NonPositiveWeight, WrongSum { want: f64, got: f64 }, ManyResiduals }` with a plain-text `Display`
  - `pub fn validate_plan(mode: Mode, order_qty: f64, legs: &[Leg]) -> Result<(), PlanError>`: at least one leg, no repeated portfolio, every weight > 0, at most one `residual`. `Fixed` weights sum to `order_qty`, `Percent` weights to 100 (both within 1e-8).

- [ ] **Step 1: Write the failing tests** in `src/allocations/split.rs` `mod tests`:
  - `split_qty_sums_to_total_for_random_inputs` (500 seeded cases: random total in units, random lot, 1 to 7 legs; the sum of `to_units` equals `to_units(total)` and no part is negative)
  - `largest_remainder_gives_the_extra_lot_to_the_biggest_fraction` (10 lots with weights 1:1:1 give 4,3,3 in leg order; 7 lots with weights 5:3:2 give 4,2,1)
  - `lot_step_keeps_every_part_a_lot_multiple_except_the_residual` (lot 10, total 1005: parts are multiples of 10, the residual leg carries the 5)
  - `sub_lot_rest_goes_to_the_residual_leg` (the marked leg, not the first)
  - `a_leg_may_get_zero` (1 lot over 3 legs)
  - `fixed_plan_full_fill_gives_the_fixed_quantities` (weights 30, 70, total 100 give 30, 70)
  - `fixed_plan_part_fill_uses_the_weights` (weights 30, 70, total 50 give 15, 35)
  - `split_fee_sums_to_total_and_follows_quantity` (fee 1.00000001 over quantities 3, 3, 4)
  - `validate_plan_rules` (each `PlanError` once; `Fixed` sum must equal `order_qty`; `Percent` must be 100)

- [ ] **Step 2: Run, expect a compile failure** (module missing)
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms allocations::split` -> FAIL.

- [ ] **Step 3: Implement** `split.rs`. Pure: no I/O, no clock. Integer maths in `i128`. `src/allocations/mod.rs` declares `pub mod split;`.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(allocations): exact split rules for block orders`

---

### Task 2: Migration 0094 and the plan store

**Files:**
- Create: `db/migrations/ods/oms/0094_ALLOCATION_PLAN.sql`, `src/allocations/plan.rs`
- Modify: `src/allocations/mod.rs`, `src/setup/database/assets.rs` (count `94` -> `95`)

**Interfaces:**
- Migration produces:
  - `allocation_plan(order_id UUID PK -> order_state, mode TEXT NOT NULL CHECK (mode IN ('fixed','percent','weight')), status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','done','failed')), reason TEXT, created_by UUID, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), allocated_at TIMESTAMPTZ)`
  - `allocation_plan_leg(order_id UUID -> allocation_plan ON DELETE CASCADE, portfolio_id UUID -> portfolio, weight NUMERIC NOT NULL CHECK (weight > 0), residual BOOLEAN NOT NULL DEFAULT false, position INTEGER NOT NULL, PK(order_id, portfolio_id))`, a unique partial index on `(order_id) WHERE residual`, and an index on `(portfolio_id)` for the kill query
  - `allocation_fee(order_id UUID, fee_id TEXT, to_portfolio_id UUID -> portfolio, from_portfolio_id UUID -> portfolio, instrument_id TEXT NOT NULL, amount NUMERIC NOT NULL, currency TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PK(order_id, fee_id, to_portfolio_id), FK (order_id, fee_id) -> order_fee)`
- Produces (`allocations::plan`):
  - `pub enum PlanStatus { Pending, Done, Failed }`
  - `pub struct Plan { pub order_id: Uuid, pub mode: Mode, pub status: PlanStatus, pub reason: Option<String>, pub legs: Vec<Leg> }` (legs in `position` order)
  - `pub async fn save_plan(tx: &mut PgConnection, order_id: Uuid, mode: Mode, legs: &[Leg], created_by: Uuid) -> Result<(), sqlx::Error>`
  - `pub async fn load_plan(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Plan>, sqlx::Error>`
  - `pub async fn load_plan_locked(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Plan>, sqlx::Error>` (`FOR UPDATE`)

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`) in `src/allocations/plan.rs`:
  - `plan_round_trips_with_leg_order` (save 3 legs, load, same order and weights)
  - `one_residual_per_plan` (a second `residual = true` leg fails in the database)
  - `a_missing_portfolio_is_refused` (FK)
  - `allocation_fee_needs_its_order_fee` (FK)
  - The `assets.rs` count test now expects `95`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms allocations::plan setup::database::assets -- --ignored --skip real_docker` -> FAIL (no tables, count is 94).

- [ ] **Step 3: Implement** the migration and `plan.rs`. Update the count.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(allocations): plan tables and store (migration 0094)`

---

### Task 3: Booking core and the manual endpoint

**Files:**
- Create: `src/allocations/apply.rs`, `src/allocations/api.rs`
- Modify: `src/allocations/mod.rs`, `src/handlers.rs` (remove the "Post-trade allocation" section, about lines 855 to 1075), `src/main.rs` (routes for `/orders/:id/allocations`, OpenAPI paths), `src/positions.rs`, `src/authz_route_tests.rs` (callers of `handlers::create_allocations` and `handlers::list_allocations`)

**Interfaces:**
- Produces (`allocations::apply`):
  - `pub(crate) struct Block { pub order_id: Uuid, pub portfolio_id: Uuid, pub instrument_id: String, pub side: OrderSide, pub status: OrderStatus, pub cum_qty: f64, pub avg_px: Option<f64>, pub lot: Option<f64> }`
  - `pub(crate) async fn load_block(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<Block>, sqlx::Error>` (`FOR UPDATE` on the order row; `lot` from `instrument.lot_size`)
  - `pub(crate) struct Created { pub id: Uuid, pub to_portfolio_id: Uuid, pub qty: f64, pub price: f64, pub created_at: DateTime<Utc> }`
  - `pub(crate) enum ApplyError { NotTerminal, NothingFilled, NoPrice, Over { left: f64 }, ShortStaging { have: f64 }, Db(sqlx::Error) }`
  - `pub(crate) async fn apply(tx: &mut PgConnection, block: &Block, parts: &[(Uuid, f64)]) -> Result<Vec<Created>, ApplyError>`: requires the block terminal with `cum_qty > 0` and an `avg_px`. It takes `positions::lock_positions` over every portfolio first. It checks `already + new <= cum_qty` and `|staging net| >= qty`. It writes one `allocation` row and one `persist_transfer` per part, in the caller's transaction.
- Produces (`positions`): `pub async fn persist_fee_transfer(conn: &mut PgConnection, from_portfolio: Uuid, to_portfolio: Uuid, instrument_id: &str, amount: f64) -> Result<(), sqlx::Error>` (quote effect only: `apply_fee(-amount)` on `from`, `apply_fee(amount)` on `to`; locks both in one order). `replay_sql` replays `allocation_fee` rows as quote fees. They commute, so they take no ordering key.
- `allocations::api` holds `create_allocations`, `list_allocations`, `Allocation`, `CreateAllocations`, `AllocationSplit` (moved; same paths and shapes). Changes: an order with a plan answers 409; a non-terminal order answers 409; each target needs `Permission::OrdersCreate` (was `PositionsView`). It still publishes with `event_bus::publish_transfer`.

- [ ] **Step 1: Write the failing tests**
  - Route tests in `src/allocations/api.rs` and `src/authz_route_tests.rs`: `manual_allocation_refused_while_the_order_works` (409), `manual_allocation_refused_when_a_plan_exists` (409), `manual_allocation_needs_orders_create_on_targets` (403). The existing `authz_route_tests` cases stay green.
  - DB (`#[ignore]`) in `src/allocations/apply.rs`: `a_child_gets_no_fill_event` (after `apply`, `order_event` has no row for any child portfolio, and the sum of `position.net_qty` over staging and children equals the fill), `apply_refuses_more_than_cum_qty` (`ApplyError::Over`), `apply_refuses_when_staging_is_short` (`ShortStaging`), `transfer_realizes_no_pnl_on_staging`.
  - DB in `src/positions.rs` `mod db`: `fee_transfer_moves_realized_pnl_and_rebuild_keeps_it` (fee on staging, transfer, `rebuild_position` on both, same numbers).

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms allocations authz_route_tests positions -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Move the handlers and keep the paths. Add `apply`, `persist_fee_transfer` and the `replay_sql` union.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS. Also `cargo test --bin oms` without `--ignored` -> PASS.

- [ ] **Step 5: Commit** `refactor(allocations): one booking path, terminal-only manual allocation`

---

### Task 4: Finalize and sweep

**Files:**
- Create: `src/allocations/finalize.rs`
- Modify: `src/allocations/mod.rs`, `src/event_bus.rs` (`alloc_poke`), `src/main.rs` (spawn next to `stop_watch::supervise`, about line 1702), `src/ingest/apply.rs` (poke after a booked terminal state), `src/order_entry.rs` (`cancel_locally` pokes), `src/alerts.rs` (`ALLOCATION_FAILED` constant)

**Interfaces:**
- Produces (`allocations::finalize`):
  - `pub enum Outcome { Done { rows: usize }, NothingToDo, NotTerminal, Failed(String) }`
  - `pub async fn finalize(pool: &PgPool, bus: &EventBus, order_id: Uuid) -> Result<Outcome, sqlx::Error>`: one transaction. It loads the plan `FOR UPDATE` and the block. If `status != 'pending'` it returns `NothingToDo`. If the block is not terminal it returns `NotTerminal`. It computes the parts with `split_qty(cum_qty, lot, legs)`, drops zero parts, calls `apply`, then splits quote fees (`split_fee` over the allocated quantities; the residual leg takes the rest) into `allocation_fee` plus `persist_fee_transfer`. It sets `status = 'done'` and `allocated_at`. On an `ApplyError` that is not `Db`, the transaction rolls back, a second short transaction sets `status = 'failed'` with the reason, and `alerts::raise` fires `ALLOCATION_FAILED`. A block with `cum_qty = 0` becomes `done` with no rows.
  - `pub async fn split_new_fees(pool: &PgPool, bus: &EventBus, order_id: Uuid) -> Result<usize, sqlx::Error>`: for a `done` plan, splits each quote `order_fee` row that has no `allocation_fee` rows yet, by the stored `allocation` quantities.
  - `pub async fn sweep(pool: &PgPool, bus: &EventBus) -> Result<usize, sqlx::Error>`: `finalize` for every `pending` plan whose order is terminal, then `split_new_fees` for `done` plans with unsplit fees.
  - `pub async fn run(state: AppState, poke: Poke)`: loops on the poke or a 5 s timer and calls `sweep`.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`, a seeded block order with fills):
  - `allocated_rows_sum_to_cum_qty` (odd quantity, lot 1, 3 legs)
  - `every_child_books_at_the_final_avg_px` (two fills at different prices; each child's `avg_cost` equals the order `avg_px`)
  - `staging_book_ends_flat_with_no_realized_pnl`
  - `a_sell_block_closes_the_childrens_longs` (a child long 10, the block sells 4 at a gain: the child's realized P&L is right)
  - `two_sweeps_allocate_once` (two concurrent `sweep` calls give one set of rows)
  - `finalize_is_idempotent_after_restart` (call twice with a new pool in between)
  - `cancel_with_partial_fill_allocates_the_part`
  - `cancel_with_no_fill_is_done_with_no_rows`
  - `failed_allocation_books_nothing_and_alerts` (the staging position is removed first; the plan is `failed`, zero `allocation` rows, one alert)
  - `fees_split_to_the_total_and_move_realized_pnl` (the child fee shares sum to the order fee; the staging fee is zero after)
  - `late_fee_after_allocation_is_split_once` (a fee booked after `done`; two sweeps; one share per child)
  - `base_fee_stays_on_staging`

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms allocations::finalize -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Poke where an order reaches a terminal status (ingest `book`, `cancel_locally`, expiry). The sweep alone is enough for correctness. The poke only makes it quick.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(allocations): allocate terminal blocks once at the final average price`

---

### Task 5: Placement with child checks

**Files:**
- Create: `src/allocations/gate.rs`
- Modify: `src/handlers.rs` (`SubmitOrderRequest.allocation`), `src/order_entry.rs` (`submit_inner`), `src/allocations/mod.rs`

**Interfaces:**
- Produces (`handlers`): `pub struct AllocationRequest { pub mode: String, pub legs: Vec<AllocationLegRequest> }`, `pub struct AllocationLegRequest { pub portfolio_id: Uuid, pub weight: f64, pub residual: Option<bool> }`, and `SubmitOrderRequest.allocation: Option<AllocationRequest>`.
- Produces (`allocations::gate`): `pub(crate) async fn check_and_save(tx: &mut PgConnection, state: &AppState, auth: &AuthContext, origin: &Origin, portfolio_id: Uuid, cmd: &SubmitOrder, req: &AllocationRequest, child_facts: impl Fn(Uuid) -> GateFacts<'_>) -> Result<(), RiskCheckError>` (the exact shape may differ; the contract is below).
- Contract: the order type is market or limit with no contingency, and the origin is the API. The mode and weights pass `validate_plan`. The caller has `can_allocate` on the staging portfolio and the `Allocate` grant. The caller has `Permission::OrdersCreate` on every child. Each child's share (`split_qty(cmd.quantity, lot, legs)`, zero shares skipped) runs through `risk_gate` with `Phase::Placement`. Any `Rejected` refuses the block, with the child's portfolio code in the reason. Any `Verdict::Hold` refuses it with "child needs approval". The plan is saved with `save_plan` in the order's transaction. A refusal is recorded the same way as a risk refusal.

- [ ] **Step 1: Write the failing tests** (`#[ignore]` for DB; `request()` helper in the `order_entry` tests):
  - `block_refused_when_a_child_is_restricted` (code `compliance_blocked`, the message names the child)
  - `block_refused_when_a_child_would_be_held` (child threshold below its share)
  - `block_refused_when_a_child_is_halted`
  - `block_refused_when_a_child_breaches_a_limit`
  - `block_needs_orders_create_on_every_child` (403)
  - `block_needs_can_allocate_on_the_staging_portfolio` (403)
  - `block_refused_for_stop_and_contingent_orders`
  - `block_refused_from_fix_and_strategy_origins`
  - `a_good_block_stores_its_plan_with_the_order` (plan row, legs, status `pending`, order `submitted`)
  - `a_refused_block_stores_no_plan`
  - `a_close_in_a_long_only_child_passes` (a sell block share that only reduces)
  - `plan_request_parses_modes` (and rejects an unknown mode)

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms order_entry allocations::gate -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Run the child gates after the staging gate and before the order transaction commits. Keep `only_risk_gate_calls_compliance_evaluate` green: children go through `risk_gate`, never `compliance::evaluate`.

- [ ] **Step 4: Run, expect pass** (same command), then `cargo test --bin oms boundary_tests` -> PASS.

- [ ] **Step 5: Commit** `feat(allocations): block orders with a plan, each child checked at placement`

---

### Task 6: Kill and cancel

**Files:**
- Modify: `src/risk_kill.rs` (`open_orders`)

**Interfaces:**
- `open_orders`, for a portfolio set, also returns open blocks whose plan has a leg in that set: `... OR order_id IN (SELECT l.order_id FROM allocation_plan_leg l JOIN order_state o ON o.order_id = l.order_id WHERE l.portfolio_id = ANY($1) AND o.status IN {OPEN})`. The owner branch is unchanged: a principal kill already cancels that principal's orders.
- The flatten step is unchanged. A child flattened before the block is allocated keeps its allocated share. The docs page says so.

- [ ] **Step 1: Write the failing tests** in `src/risk_kill.rs` `mod tests`:
  - `killing_a_child_cancels_the_block_and_allocates_the_part` (kill child A; the block cancels; one `finalize`; A and B hold their parts)
  - `killing_the_staging_portfolio_cancels_its_block`
  - `kill_does_not_touch_a_block_that_names_other_portfolios` (kill an unrelated portfolio; the block stays open)
  - `kill_all_cancels_a_block_once`

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms risk_kill -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement** the query change.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(allocations): a kill on a child cancels its open blocks`

---

### Task 7: Allocation report

**Files:**
- Create: `src/allocations/report.rs`
- Modify: `src/allocations/api.rs`, `src/allocations/mod.rs`, `src/main.rs` (routes `/orders/:id/allocation-report` and `/allocations`; OpenAPI paths; the authz route table test near lines 357 and 2165)

**Interfaces:**
- Produces (`allocations::report`):
  - `pub struct CurrencyAmount { pub currency: String, pub amount: f64 }`
  - `pub struct ReportLeg { pub portfolio_id: Uuid, pub portfolio_code: String, pub weight: f64, pub qty: f64, pub price: f64, pub notional: f64, pub fees: Vec<CurrencyAmount> }`
  - `pub struct Report { pub order_id: Uuid, pub symbol: String, pub side: String, pub mode: String, pub status: String, pub reason: Option<String>, pub filled_qty: f64, pub avg_px: Option<f64>, pub legs: Vec<ReportLeg>, pub unsplit_fees: Vec<CurrencyAmount> }`
  - `pub async fn build(conn: &mut PgConnection, order_id: Uuid, viewable: &[Uuid]) -> Result<Option<Report>, sqlx::Error>`: legs only for `viewable` portfolios
  - `pub fn to_csv(r: &Report) -> String`: header `portfolio,weight,qty,price,notional,fee_currency,fee`; one row per leg per fee currency; a final `TOTAL` row; a field with a comma or quote is quoted; a cell that starts with `=`, `+`, `-` or `@` gets a leading `'`
  - Routes: `GET /orders/{id}/allocation-report` (`?format=csv` returns `text/csv`) and `GET /allocations` (blocks the caller can view, newest first, `Vec<BlockSummary { order_id, symbol, side, status, filled_qty, avg_px, children }>`)

- [ ] **Step 1: Write the failing tests**
  - Pure: `csv_has_header_leg_rows_and_total`, `csv_quotes_commas_and_neutralizes_formulas`, `csv_total_equals_filled_qty`.
  - DB (`#[ignore]`): `report_lists_children_qty_price_and_fee_share`, `report_hides_children_the_caller_cannot_view`, `report_for_a_pending_block_shows_weights_and_no_qty`, `report_needs_view_access_on_the_block` (403), `unsplit_base_fee_is_listed`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=... cargo test --bin oms allocations::report -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement** `report.rs` and the routes. Both routes use the same access rule as the order read (`require_order_grant(View)`).

- [ ] **Step 4: Run, expect pass** (same command) -> PASS. Then `cargo test --bin oms` -> PASS.

- [ ] **Step 5: Commit** `feat(allocations): allocation report as JSON and CSV`

---

### Task 8: Web (ticket, blotter, report page)

**Files:**
- Create: `clients/web/src/components/trading/AllocationPlan.tsx`, `clients/web/src/components/trading/splitQty.ts`, `clients/web/src/pages/trading/Allocations.tsx`
- Modify: `clients/web/src/components/trading/OrderTicket.tsx`, `clients/web/src/components/trading/TradeBlotter.tsx`, `clients/web/src/components/trading/types.ts`, `clients/web/src/api/types.ts`, `clients/web/src/App.tsx` (route `allocations`), the nav list that holds `approvals`

**Interfaces:**
- `splitQty(total: number, lot: number | null, legs: { weight: number; residual?: boolean }[]): number[]` (a TS port of `split_qty`, integer maths in 1e-8 units).
- `AllocationPlan({ portfolios, quantity, value, onChange })`: a shadcn `Switch` "Allocate", a `Select` for the mode, and a `Table` of legs (portfolio `Select`, weight `Input`, a residual radio). It shows the sum against the order quantity (fixed) or 100 (percent) and the planned share per leg. The submit button is disabled while the plan is invalid.
- `AllocationPlanValue = { mode: "fixed" | "percent" | "weight"; legs: { portfolio_id: string; weight: number; residual?: boolean }[] }`. The ticket sends it as `allocation`.
- Ticket: the Allocate switch shows only when the user has `can_allocate` on the chosen portfolio, and hides for stop and advanced orders.
- Blotter: a block order shows a "Block" `Badge` and "n portfolios". Its detail lists the allocation rows (`GET /orders/{id}/allocations`) and links to the report.
- `Allocations` page: the block list (`GET /allocations`), the report `Table` for one block, and a "Download CSV" `Button` (`?format=csv`).

- [ ] **Step 1: Write the failing tests** (vitest, next to the files):
  - `splitQty.test.ts`: `ts_split_matches_rust_vectors` (the same vectors as Task 1: 10 lots 1:1:1 give 4,3,3; 7 lots 5:3:2 give 4,2,1; lot 10 total 1005 with a residual leg)
  - `AllocationPlan.test.tsx`: `fixed_plan_must_sum_to_quantity`, `percent_plan_must_sum_to_100`, `submit_is_disabled_for_an_invalid_plan`, `switch_hidden_without_can_allocate`
  - `Allocations.test.tsx`: `report_table_shows_children_and_total`, `csv_button_calls_the_csv_url`

- [ ] **Step 2: Run, expect fail**
  `cd clients/web && npm test -- splitQty AllocationPlan Allocations` -> FAIL.

- [ ] **Step 3: Implement** with shadcn/ui components and the app theme only. No new UI library.

- [ ] **Step 4: Run, expect pass**
  `cd clients/web && npm test && npm run build` -> PASS. Then `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo build` (the binary embeds `dist`) -> PASS.

- [ ] **Step 5: Commit** `feat(web): allocate option in the ticket, block rows and the allocation report`

---

### Task 9: Docs

**Files:**
- Create: `docs-site/src/content/docs/trade/allocations.md`
- Modify: `docs-site/astro.config.mjs` (add `"trade/allocations"` after `"trade/compliance"`), `docs/contributing/architecture.md` (a row in "Where things live": Block orders and allocations -> `src/allocations/`; one sentence under Order flow), `docs-site/src/content/docs/trade/api.md` (the new field and routes), `docs-site/src/content/docs/trade/risk-and-kill.md` (a kill on a child cancels its blocks)

**Interfaces:** none. The page covers: what a block is; the staging portfolio; the three plan modes with a worked rounding example; when allocation runs (at the end, at the average price); partial fill and cancel; fees; the checks at placement and what is refused; the report and CSV; limits (no re-allocation, one venue account, a child's trade-time P&L starts at the allocation time, base fees stay on the staging book).

- [ ] **Step 1: Write the failing check.** Add the sidebar entry first, with no page yet.

- [ ] **Step 2: Run** `cd docs-site && npm run build` -> FAIL, and the error names `trade/allocations`.

- [ ] **Step 3: Write** the page and the other edits.

- [ ] **Step 4: Run, expect pass**
  `cd docs-site && npm run build` -> PASS. Then `graft build`.

- [ ] **Step 5: Commit** `docs(allocations): block orders page and architecture notes`
