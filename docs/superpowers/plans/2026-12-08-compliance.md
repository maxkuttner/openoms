# Pre-trade Compliance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A restricted list (block, or allow by group), fixed portfolio rules (no instrument class, no asset class, long only), and four-eyes approval above a notional threshold, all audited in the order history, with admin screens, an approvals queue and a docs page.

**Architecture:** Pure rules in `crates/risk/src/compliance.rs`. The binary loads facts and applies them at the end of `order_entry::risk_gate`, so every order path is covered with no new call site. A held order is the order row in status `pending_approval` (like `armed`). `src/approvals.rs` owns approve, reject and expiry. Routes sit in `src/compliance_api.rs`. All state is in Postgres.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, utoipa), React + TS with shadcn/ui, Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-08-compliance-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- Never use the `.env` database. `#[ignore]` DB tests run only with `OMS_TEST_DATABASE_URL` set to a throwaway Postgres, always with `-- --ignored --skip real_docker` (real_docker deletes `oms-postgres`/`oms-pgdata`). Every test pool comes from `strategies::test_support::dev_pool`.
- `crates/risk` stays pure: no I/O, no clock, no storage.
- Compliance runs only inside `risk_gate`. No path calls `compliance::evaluate` itself.
- A hold exists only in `Phase::Placement`. `Trigger` and `Approval` can block, never hold.
- No compliance block ever stops an order that only reduces the position. `Origin::Flatten` is never held.
- Only `approvals.rs` moves an order out of `pending_approval` (besides cancel, kill and expiry, which go through `cancel_locally`). Each takes the order row `FOR UPDATE` and checks the status under the lock.
- The submitter never approves their own order. The check is in `approvals::approve`, not only in the API.
- Every decision is an order event. Every settings change writes one `risk_event` row.
- Oms-schema tables are unprefixed, in `db/migrations/ods/oms/`. Next free numbers: `0092`, `0093` (last is `0091`). The test in `src/setup/database/assets.rs` (`migrations(&TARGETS[1]).len()`) goes from `92` to `94`. `public` needs none.
- Code comments: short, plain, ASD-STE100 style. UI: shadcn/ui and the app theme only.
- Single user, prerelease: no compat shims. Public repo: no references to the user's servers.
- Commit per task, conventional commits.

## Review Focus

1. A path that skips compliance (REST, FIX, strategy, flatten, roll, stop trigger, contingency release). -> Task 2 `every_order_path_reaches_the_compliance_gate`, `only_risk_gate_calls_compliance_evaluate` (`boundary_tests.rs`).
2. Self-approval, or approval by someone without the permission or portfolio access. -> Task 4 `submitter_cannot_approve_own_order`, `approver_needs_permission_on_the_portfolio`.
3. Approval racing a cancel, a kill or an expiry: the order must route at most once, and never after it was cancelled. -> Task 4 `approve_and_cancel_race_has_one_winner`, `approve_after_expiry_is_refused`; Task 3 `kill_cancels_pending_orders`.
4. A stale approved order routed without a new check (price moved, portfolio halted, restriction added while it waited). -> Task 4 `approve_runs_the_gate_again`.
5. A closing order wrongly blocked or held (restricted instrument, long only, kill-flatten, flip through zero). -> Task 1 `a_close_is_never_blocked`, `a_flip_through_zero_is_not_a_close`; Task 2 `kill_flatten_passes_restriction_and_halt_with_no_hold`.

---

### Task 1: Migration 0092 and pure compliance rules

**Files:**
- Create: `db/migrations/ods/oms/0092_COMPLIANCE.sql`, `crates/risk/src/compliance.rs`
- Modify: `crates/risk/src/lib.rs`, `src/setup/database/assets.rs` (count 92 -> 93 for now; Task 4 moves it to 94)

**Interfaces:**
- Migration produces:
  - `restricted_instrument(instrument_id BIGINT PK, mode TEXT NOT NULL CHECK (mode IN ('BLOCK','ALLOW_GROUPS')), reason TEXT, created_by UUID, created_at TIMESTAMPTZ)`
  - `restricted_instrument_group(instrument_id BIGINT -> restricted_instrument ON DELETE CASCADE, group_id UUID -> user_group ON DELETE CASCADE, PK(instrument_id, group_id))`
  - `portfolio_rule(portfolio_id UUID -> portfolio, kind TEXT CHECK IN ('NO_INSTRUMENT_CLASS','NO_ASSET_CLASS','LONG_ONLY'), value TEXT NULL, unique on (portfolio_id, kind, COALESCE(value,'')), CHECK ((value IS NULL) = (kind = 'LONG_ONLY')))`; value lists match the `instrument` CHECK lists
  - `portfolio_approval(portfolio_id UUID PK -> portfolio, threshold_notional NUMERIC NOT NULL CHECK (> 0), expires_after_minutes INTEGER NOT NULL DEFAULT 1440 CHECK (> 0), updated_at)`
  - `order_state.approval_expires_at TIMESTAMPTZ NULL`, `order_state.approval_reason TEXT NULL`, partial index `idx_order_state_pending ON order_state(portfolio_id) WHERE status = 'pending_approval'`
- Produces (`risk::compliance`):
  - `pub enum Phase { Placement, Trigger, Approval }`
  - `pub enum Rule { NoInstrumentClass(String), NoAssetClass(String), LongOnly }` with `pub fn id(&self) -> String` (`rule:no_instrument_class:OPTION`, `rule:long_only`)
  - `pub enum Restriction { Block, AllowGroups { caller_in_group: bool } }` (rule ids `restricted:block`, `restricted:allow_groups`)
  - `pub struct OrderFacts { pub buy: bool, pub quantity: f64, pub net_position: f64, pub working_sell: f64, pub instrument_class: String, pub asset_class: String, pub notional: Option<f64>, pub strategy: bool, pub flatten: bool, pub grouped: bool }`
  - `pub struct ComplianceInput { pub phase: Phase, pub facts: OrderFacts, pub restriction: Option<Restriction>, pub rules: Vec<Rule>, pub threshold: Option<f64> }`
  - `pub enum Decision { Pass { checked: Vec<String> }, Block { rule_id: String, message: String }, Hold { reason: String } }`
  - `pub fn reduces_only(buy: bool, quantity: f64, net_position: f64) -> bool`
  - `pub fn evaluate(input: &ComplianceInput) -> Decision`
  - Only `Phase::Placement` may return `Hold`.

- [ ] **Step 1: Write failing tests** in `crates/risk/src/compliance.rs` (`mod tests`):
  - `a_blocked_instrument_refuses_new_exposure`: `Restriction::Block`, buy to open -> `Block { rule_id: "restricted:block" }`.
  - `a_close_is_never_blocked`: `Block` restriction and a `NoInstrumentClass("OPTION")` rule on an OPTION, sell 5 of net +5 -> `Pass`.
  - `a_flip_through_zero_is_not_a_close`: sell 8 of net +5 on a blocked instrument -> `Block`.
  - `allow_list_passes_a_member_and_blocks_others`: `AllowGroups{caller_in_group:true}` -> `Pass` with `restricted:allow_groups` in `checked`; `false` -> `Block { rule_id: "restricted:allow_groups" }`.
  - `no_instrument_class_blocks_that_class_only`: OPTION blocked, SPOT passes.
  - `long_only_counts_working_sells`: net 10, working_sell 6, sell 5 -> `Block { rule_id: "rule:long_only" }`; sell 4 -> `Pass`; a buy always passes.
  - `hold_above_threshold_in_placement`: threshold 1000, notional 1500 -> `Hold`; notional 1000 -> `Pass` (the limit itself passes).
  - `unvalued_order_is_held_when_a_threshold_exists`: `notional: None`, threshold set -> `Hold`, reason contains "cannot value".
  - `trigger_and_approval_never_hold`: the hold case in `Trigger` and in `Approval` -> `Pass`.
  - `flatten_is_never_held`: `flatten: true` over threshold -> `Pass`.
  - `strategy_over_threshold_is_blocked_not_held`: `strategy: true` -> `Block { rule_id: "approval_required" }`.
  - `a_grouped_order_over_threshold_is_blocked`: `grouped: true` -> `Block { rule_id: "approval_needs_plain_order" }`.
  - `no_settings_pass_with_nothing_checked`: no restriction, no rules, no threshold -> `Pass { checked: [] }`.
- [ ] **Step 2: Run, expect fail** (compile error: module missing):
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test -p risk compliance`
- [ ] **Step 3: Implement** the migration and `compliance.rs`. Block rules run first (restriction, then rules in list order). The hold test runs last, only if nothing blocked. A reducing order skips restriction and rules and records nothing for them. Comments plain and short.
- [ ] **Step 4: Run pass:** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test -p risk compliance && OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms assets` (the count test expects 93).
- [ ] **Step 5: Commit:** `feat(risk): compliance tables and pure rules`

---

### Task 2: Gate in `risk_gate`, block rules and audit events

**Files:**
- Create: `src/compliance.rs` (loads facts, calls the pure rules)
- Modify: `src/order_entry.rs` (`GateFacts`, `risk_gate`, `submit_inner`, `trigger_stop`, `route_released`), `src/domain/orders/events.rs`, `src/order_events.rs`, `src/main.rs` (`mod compliance;`), `src/boundary_tests.rs`

**Interfaces:**
- Consumes: `risk::compliance::*` (Task 1), `user_group_member`, the positions read model, `risk_engine::order_price`.
- Produces:
  - `pub(crate) async fn compliance::decide(tx: &mut PgConnection, auth: &AuthContext, portfolio_id: Uuid, cmd: &SubmitOrder, ctx: &Ctx) -> Result<Decision, sqlx::Error>`
  - `pub(crate) struct Ctx { pub phase: Phase, pub instrument_class: String, pub asset_class: String, pub price: Option<f64>, pub contract_size: f64, pub quote_currency: String, pub flatten: bool, pub strategy: bool, pub grouped: bool, pub exclude_order: Option<Uuid> }`
  - `risk_gate(...)` returns `Result<Verdict, RiskCheckError>`; `pub(crate) enum Verdict { Pass { checked: Vec<String> }, Hold { reason: String } }`. `GateFacts` gains `phase: Phase`, `instrument_class: &str`, `asset_class: &str`, `grouped: bool`.
  - Event `OrderEventType::ComplianceChecked` (`compliance_checked`), payload `ComplianceChecked { decision: String, rules: Vec<String> }`. Summary: `compliance: pass (rule:long_only, restricted:allow_groups)` or `compliance: held for approval (<reason>)`.
  - A block reuses `record_rejection` with reason `compliance:<rule id>: <message>` and error code `compliance_blocked`.
  - `submit_inner` writes `compliance_checked` in TX1 when `checked` is not empty or the verdict is a hold.
  - `trigger_stop` and `route_released` pass `Phase::Trigger`. A block cancels the stop or leg with the reason, as a risk refusal does today.

- [ ] **Step 1: Write failing tests**
  - `src/compliance.rs` (`#[ignore]`, `dev_pool`): `restriction_and_group_membership_load_from_the_database`, `net_position_and_working_sells_load_per_portfolio`.
  - `src/order_entry.rs` tests (`#[ignore]`):
    - `every_order_path_reaches_the_compliance_gate`: one restricted instrument. Submit with `Origin::Api`, `Origin::Fix`, as a strategy principal, as a roll leg, via `trigger_stop` on a stop armed before the restriction, and via a released bracket leg. Each is refused. REST gets `compliance_blocked`. The trigger and the leg end `canceled` with a reason starting `compliance:`.
    - `a_restricted_close_passes_and_records_no_block`: long position, restricted, sell to close is accepted.
    - `kill_flatten_passes_restriction_and_halt_with_no_hold`: `submit_kill_flatten` on a restricted instrument in a `Halted` portfolio, threshold below the notional -> accepted, status not `pending_approval`.
    - `a_block_is_an_order_rejected_event_with_the_rule_id`: last event `order_rejected`, reason starts `compliance:rule:no_instrument_class:OPTION`.
    - `a_pass_with_rules_writes_compliance_checked`: events `order_submitted`, `compliance_checked`, ...; a portfolio with no settings writes none.
    - `compliance_runs_after_risk`: an order that breaks a risk limit and a rule is refused with the risk code, unchanged.
  - `src/order_events.rs`: `compliance_checked_summary_names_the_rules`.
  - `src/boundary_tests.rs`: `only_risk_gate_calls_compliance_evaluate` (source scan: `compliance::evaluate` only in `src/compliance.rs`; `compliance::decide` only in `src/order_entry.rs`).
- [ ] **Step 2: Run, expect fail:**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms compliance_checked_summary only_risk_gate` (compile errors: items missing), then
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=<throwaway> cargo test --bin oms compliance -- --ignored --skip real_docker`
- [ ] **Step 3: Implement.** `decide` loads: the restriction row and `caller_in_group` (`EXISTS` on `user_group_member` joined to `restricted_instrument_group`), the portfolio rules and threshold, the net position and working sells for the portfolio and instrument (leave out `exclude_order`), and the notional (`quantity x price x contract_size`; `None` if no price, or `quote_currency` differs from the portfolio base currency). Then call `risk::compliance::evaluate`. `risk_gate` calls `decide` last, after the risk branch returns `Ok`. Map `Block` to `RiskRejection { code: "compliance_blocked", .. }`. Take no new locks.
- [ ] **Step 4: Run pass:** the step 2 commands, plus `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --workspace` (non-ignored).
- [ ] **Step 5: Commit:** `feat(compliance): restricted list and portfolio rules in the order gate`

---

### Task 3: `pending_approval` status, hold in order entry, kill and cancel

**Files:**
- Modify: `src/domain/orders/state.rs` (`OrderStatus::PendingApproval`, `as_str` = `pending_approval`), `src/domain/orders/lifecycle.rs`, `src/domain/orders/commands.rs`, `src/domain/orders/events.rs`, `src/domain/orders/aggregate.rs`, `src/order_events.rs`, `src/order_entry.rs` (`submit_inner`, `cancel_one`, `cancel_locally`), `src/risk_engine.rs` (two `status IN (...)` lists), `src/rolls.rs` (one list), `src/risk_kill.rs` (`OPEN`), `src/strategies/control.rs` if it lists open statuses

**Interfaces:**
- Produces:
  - `OrderStatus::PendingApproval`. Allowed commands there: `CancelOrder`, `ApproveOrder`, `RejectApproval` (like `Armed` in `lifecycle.rs`). `is_terminal` is false.
  - `OrderCommand::HoldForApproval(HoldForApproval { order_id, reason, expires_at })`: `Submitted -> PendingApproval`. Event `ApprovalRequested { reason, expires_at }` (`approval_requested`).
  - `OrderCommand::ApproveOrder(ApproveOrder { order_id, approver })`: `PendingApproval -> Submitted`. Event `ApprovalGranted { approver }` (`approval_granted`). For a synthetic stop the caller then sends `ArmOrder`.
  - `OrderCommand::RejectApproval(RejectApproval { order_id, approver, reason })`: event `ApprovalRejected { approver, reason }` (`approval_rejected`). The order is then cancelled as a local cancel.
  - Summaries: `held for approval: <reason>`, `approved by <name>`, `approval rejected by <name>: <reason>`.
  - `submit_inner` on `Verdict::Hold`: stores the order, appends `order_submitted`, `compliance_checked` (hold), `approval_requested`, sets `approval_expires_at = now() + expires_after_minutes` and `approval_reason`, commits, and returns the order id **without routing** (same early return as the synthetic branch).
  - The `OPEN` lists in `risk_engine.rs` (two), `rolls.rs` and `risk_kill.rs` include `'pending_approval'`.

- [ ] **Step 1: Write failing tests**
  - `src/domain/orders/` (pure): `pending_approval_allows_only_cancel_approve_and_reject`, `a_pending_order_is_not_terminal`, `hold_moves_submitted_to_pending_approval`, `approve_moves_pending_to_submitted`.
  - `src/order_events.rs`: `approval_events_have_readable_summaries`.
  - `src/order_entry.rs` (`#[ignore]`): `an_order_over_the_threshold_is_held_and_not_routed` (status `pending_approval`, no `external_order_id`, no adapter call, events `order_submitted, compliance_checked, approval_requested`), `an_order_at_the_threshold_routes`, `a_pending_order_counts_as_open_for_the_order_cap` (like `an_armed_stop_counts_as_an_open_order_for_the_cap`), `a_pending_order_counts_as_working_exposure`, `the_submitter_can_cancel_a_pending_order_locally` (status `canceled`, no venue call), `a_pending_synthetic_stop_is_held`, `a_strategy_order_over_the_threshold_is_blocked_not_held`, `a_bracket_entry_over_the_threshold_is_blocked`.
  - `src/risk_kill.rs` (`#[ignore]`): `kill_cancels_pending_orders` (like `kill_cancels_armed_stops`).
- [ ] **Step 2: Run, expect fail:**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms pending_approval` (compile errors), then
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=<throwaway> cargo test --bin oms pending -- --ignored --skip real_docker`
- [ ] **Step 3: Implement** the status, commands, events and the hold branch. Add the status to every open-order SQL list (find them with `graft grep "'armed'"` and decide each one). The order list endpoint returns `status` as a string: no change there. Cancel of a pending order goes through `cancel_locally` (no venue id), as for `armed`.
- [ ] **Step 4: Run pass:** the step 2 commands, plus `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --workspace`.
- [ ] **Step 5: Commit:** `feat(orders): pending_approval status and hold at placement`

---

### Task 4: Approve, reject and expire

**Files:**
- Create: `src/approvals.rs`, `db/migrations/ods/oms/0093_COMPLIANCE_PERMISSIONS.sql`
- Modify: `src/authz.rs` (`Permission::OrdersApprove` = `orders.approve`), `src/main.rs` (`mod approvals;`, spawn `approvals::supervise` next to `risk_watch::supervise`), `src/order_entry.rs` (widen `send_held` visibility if needed), `src/authz_schema_tests.rs`, `src/setup/database/assets.rs` (count 93 -> 94)

**Interfaces:**
- Migration 0093: `INSERT INTO role_permission (role_code, permission) VALUES ('pm','orders.approve')`; widen the `risk_event.action` CHECK to add `compliance_edit` and `approval_expire` (drop and re-add the constraint).
- Produces:
  - `pub enum ApprovalOutcome { Routed(Uuid), Armed(Uuid), Blocked { rule_id: String, reason: String }, NotPending }`
  - `pub async fn approve(state: &AppState, auth: &AuthContext, order_id: Uuid) -> Result<ApprovalOutcome, ApiError>`
  - `pub async fn reject(state: &AppState, auth: &AuthContext, order_id: Uuid, reason: String) -> Result<(), ApiError>`
  - `pub async fn expire_due(state: &AppState) -> Result<usize, ApiError>`; `pub async fn supervise(state: AppState)` ticks every 60 s.
  - `pub async fn pending(pool: &PgPool, auth: &AuthContext) -> Result<Vec<PendingOrder>, ApiError>`; `PendingOrder { order_id, portfolio_id, instrument_id, side, quantity, notional: Option<f64>, reason, submitted_by, requested_at, expires_at }`. Only portfolios where the caller holds `OrdersApprove`.
  - Steps in `approve`: `authz::require(OrdersApprove, portfolio)`; lock the order row `FOR UPDATE`; status must be `pending_approval` and not past `approval_expires_at`; `auth.principal_id != submitter` else 403 `cannot_approve_own_order`; run `risk_gate` in `Phase::Approval` with `exclude_order: Some(order_id)` and the live price; on a block, cancel with the reason and return `Blocked`; else `ApproveOrder`, append `approval_granted`, commit, then route (the `send_held` path) or arm for a synthetic stop.

- [ ] **Step 1: Write failing tests** (`src/approvals.rs`, `#[ignore]`, `dev_pool`):
  - `submitter_cannot_approve_own_order`: the submitter is a pm with `orders.approve`; 403, order still pending, no `approval_granted` event.
  - `approver_needs_permission_on_the_portfolio`: a trader, a pm of another portfolio and a viewer are refused; a pm with access and an admin pass.
  - `approve_routes_the_order_once`: a second `approve` returns `NotPending`; one `order_routed` event.
  - `approve_runs_the_gate_again`: after the hold, (a) the portfolio goes `Halted`, (b) a restriction is added, (c) the mark moves past a risk band. Each approve returns `Blocked`, the order is `canceled` with the reason, nothing is routed.
  - `approve_and_cancel_race_has_one_winner`: run `approve` and `cancel` at once, 20 times. Either the order is `canceled` and never routed, or it is routed and the cancel takes the venue path. Never both.
  - `approve_after_expiry_is_refused`: `approval_expires_at` in the past -> `NotPending`; `expire_due` cancels it.
  - `reject_cancels_with_the_reason`: events end `approval_rejected`, `order_canceled`; the reason shows in the order detail.
  - `the_submitter_cannot_reject_either`: same self rule on `reject` (the submitter withdraws with cancel).
  - `expire_due_cancels_only_overdue_orders`: two pending orders, one overdue; only it is cancelled, reason `approval timed out`.
  - `a_synthetic_stop_is_armed_on_approval`: status `armed`, not routed.
  - `pending_lists_only_portfolios_the_caller_may_approve`.
  - `src/authz.rs`: `permission_strings_match_seeded_roles` passes with `orders.approve` seeded for `pm` only.
- [ ] **Step 2: Run, expect fail** (compile error: module missing):
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=<throwaway> cargo test --bin oms approvals -- --ignored --skip real_docker`
- [ ] **Step 3: Implement.** Reuse `risk_gate`, `cancel_locally` and `send_held`. Do not open a second path to `submitted`. Every status check is under the row lock.
- [ ] **Step 4: Run pass:** the step 2 command, plus `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms authz assets`.
- [ ] **Step 5: Commit:** `feat(compliance): approve, reject and expire held orders`

---

### Task 5: Admin and approvals API

**Files:**
- Create: `src/compliance_api.rs`
- Modify: `src/main.rs` (routes, utoipa paths and schemas, `mod compliance_api;`), `src/authz_route_tests.rs`

**Interfaces:**
- Admin routes (admin only, same guard as the `admin::` routes):
  - `GET /admin/restricted-instruments`, `PUT /admin/restricted-instruments/:instrument_id` body `{ mode: "BLOCK" | "ALLOW_GROUPS", reason?: string, group_ids: Uuid[] }`, `DELETE /admin/restricted-instruments/:instrument_id`
  - `GET /admin/portfolios/:id/compliance`, `PUT /admin/portfolios/:id/compliance` body `{ rules: [{ kind, value? }], approval: { threshold_notional, expires_after_minutes } | null }` (replaces the set; validates `value` against the instrument class and asset class lists)
- Approver routes:
  - `GET /approvals` -> `Vec<PendingOrder>`
  - `POST /approvals/:order_id/approve` -> `ApprovalOutcome` as JSON
  - `POST /approvals/:order_id/reject` body `{ reason: string }` (non-empty)
- Every admin write appends one `risk_event` row (`action = 'compliance_edit'`, `actor_principal_id`, `portfolio_id` where set, `detail` = short text of the change).
- Produces `compliance_api::{list_restricted, put_restricted, delete_restricted, get_portfolio, put_portfolio, list_approvals, approve, reject}`.

- [ ] **Step 1: Write failing tests**
  - `src/compliance_api.rs` (`#[ignore]`, `dev_pool`, same style as the `limits_api` tests): `put_restricted_stores_mode_and_groups`, `allow_groups_with_no_group_is_refused_on_write` (400; an empty allow-list would block everyone, use BLOCK), `unknown_class_value_is_refused`, `threshold_must_be_positive`, `admin_writes_log_a_risk_event`, `approve_route_maps_self_approval_to_403`, `reject_needs_a_reason`.
  - `src/authz_route_tests.rs`: `compliance_admin_routes_need_admin`, `approvals_routes_need_orders_approve`, `viewer_and_trader_get_403_on_approvals`.
- [ ] **Step 2: Run, expect fail** (compile error: module missing):
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=<throwaway> cargo test --bin oms compliance_api -- --ignored --skip real_docker`
- [ ] **Step 3: Implement** handlers, validation and the OpenAPI entries. One transaction per write. The rules and the threshold of a portfolio change together.
- [ ] **Step 4: Run pass:** the step 2 command, plus `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=<throwaway> cargo test --bin oms authz_route -- --ignored --skip real_docker` and the OpenAPI snapshot test if one exists.
- [ ] **Step 5: Commit:** `feat(api): compliance settings and approvals routes`

---

### Task 6: Web: admin screens

**Files:**
- Create: `clients/web/src/pages/admin/Compliance.tsx`, `clients/web/src/compliance.ts`, `clients/web/src/compliance.test.ts`
- Modify: `clients/web/src/App.tsx` (route), `clients/web/src/nav.ts` and `nav.test.ts` (Admin entry "Compliance")

**Interfaces:**
- Produces in `compliance.ts`: `export type RestrictedInstrument`, `export type PortfolioCompliance`, `export function validateRestriction(r: RestrictedInstrument): string | null`, `export function validateApproval(a: { threshold_notional: number; expires_after_minutes: number }): string | null`, `export function ruleLabel(rule: { kind: string; value?: string }): string` (`No options`, `No CRYPTO`, `Long only`), `export function restrictionSummary(r: RestrictedInstrument, groups: { id: string; name: string }[]): string`.
- `Compliance.tsx`: one page, two sections. Restricted list (shadcn Table, `InstrumentSelect`, a mode Select, a group multi-select). Portfolio rules (per portfolio: rule checklist, approval threshold and expiry minutes). shadcn/ui and the app theme only. Saves use `partialPut` and `changedOnly`, like `RiskLimits.tsx`.

- [ ] **Step 1: Write failing tests** in `clients/web/src/compliance.test.ts`: `a_blocked_instrument_needs_no_groups`, `allow_groups_needs_at_least_one_group`, `threshold_must_be_positive`, `expiry_must_be_a_whole_number_of_minutes`, `rule_labels_are_plain`; in `nav.test.ts`: `only_admins_see_the_compliance_nav_entry`.
- [ ] **Step 2: Run, expect fail:** `cd clients/web && npx vitest run src/compliance.test.ts src/nav.test.ts`
- [ ] **Step 3: Implement** the helpers, the page and the nav entry.
- [ ] **Step 4: Run pass:** `cd clients/web && npx vitest run src/compliance.test.ts src/nav.test.ts && npm run build`
- [ ] **Step 5: Commit:** `feat(web): compliance admin screens`

---

### Task 7: Web: approvals queue and blotter; docs

**Files:**
- Create: `clients/web/src/pages/trading/Approvals.tsx`, `clients/web/src/approvals.ts`, `clients/web/src/approvals.test.ts`, `docs-site/src/content/docs/trade/compliance.md`
- Modify: `clients/web/src/components/status.tsx` (`pending_approval: "warn"`), `clients/web/src/lifecycle.ts` and `lifecycle.test.ts`, `clients/web/src/components/OrderTimeline.tsx` (new event kinds), `clients/web/src/pages/trading/Orders.tsx` (status filter, "awaiting approval" badge with the reason), `clients/web/src/nav.ts`, `clients/web/src/App.tsx`, `docs-site/astro.config.mjs` (sidebar, after `trade/stop-orders`), `docs-site/src/content/docs/changelog.md`, `docs/contributing/architecture.md` (flow note and a "Where things live" row), and the `docs-site/test/` sidebar test if it lists pages

**Interfaces:**
- Produces in `approvals.ts`: `export function canApprove(row: PendingOrder, me: { principal_id: string }): boolean` (false for the submitter), `export function expiresIn(row: PendingOrder, now: Date): string`, `export function isOpen(status: string): boolean` (includes `pending_approval`).
- `Approvals.tsx`: shadcn Table of pending orders with Approve and Reject buttons. Reject opens a Dialog that needs a reason. Approve is disabled for your own orders, with a plain tooltip. Shown to users who hold `orders.approve`.
- Docs page covers: the three settings, the order of checks, closing is never blocked, who may approve, strategies and grouped orders are blocked not held, timeout, kill, where to see decisions.

- [ ] **Step 1: Write failing tests**
  - `clients/web/src/approvals.test.ts`: `submitter_cannot_approve_in_the_ui`, `others_can_approve`, `expiry_text_counts_down`, `pending_approval_is_an_open_status`.
  - `clients/web/src/lifecycle.test.ts`: `pending_approval_shows_as_open_and_cancelable`.
  - `docs-site` sidebar test must name `trade/compliance` (add the expectation first).
- [ ] **Step 2: Run, expect fail:** `cd clients/web && npx vitest run src/approvals.test.ts src/lifecycle.test.ts` and `cd docs-site && npm test`
- [ ] **Step 3: Implement** the page, helpers, blotter changes, docs page, sidebar, changelog and architecture rows.
- [ ] **Step 4: Run pass:** `cd clients/web && npx vitest run && npm run build` and `cd docs-site && npm test && npm run build`
- [ ] **Step 5: Commit:** `feat(web): approvals queue, blotter status and compliance docs`

---

## Self-review notes

- Spec decision 1 (one gate): Task 2. Decisions 4, 5, 6: Task 1. Decisions 7, 8: Task 3. Decisions 9, 10, 11: Task 4. Decision 12: Tasks 2 to 5. Decision 14 and the web: Tasks 5 to 7.
- Release points: Tasks 1 and 2 ship alone (blocks only). Tasks 3 and 4 ship together. Tasks 5 to 7 follow.
- Docs publish on push to main: cut a release after Task 7.
