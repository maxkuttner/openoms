# Account Risk Limits and Kill Switch Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A portfolio trading state, optional portfolio limits (daily loss, gross and net exposure, open orders), and a scoped kill switch (trader, pm, admin) with resume, audit log, web controls and a docs page.

**Architecture:** Pure rules go in `crates/risk`. The binary loads data and applies them in `risk_engine.rs` (pre-trade) and a new `src/risk_watch.rs` (daily loss on marks and fills). A new `src/risk_kill.rs` owns kill and resume. Routes sit in `src/risk_api.rs`. State lives in Postgres so a restart keeps every halt.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, utoipa), React + TS with shadcn/ui, Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-08-account-risk-kill-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- Never use the `.env` database. `#[ignore]` DB tests run only with `OMS_TEST_DATABASE_URL` set to a throwaway Postgres, and always with `-- --ignored --skip real_docker` (real_docker deletes `oms-postgres`/`oms-pgdata`).
- `crates/risk` stays pure: no I/O, no clock, no storage. The caller passes the date and the numbers.
- Every order passes the portfolio gate: REST, FIX acceptor, strategy, flatten. No order path skips it. A flatten order is a reducing order, so `Reducing` admits it and `Halted` does not.
- State only gets stricter by itself: the watcher and the kill never loosen a state. Only a manual resume loosens it.
- The kill never logs a strategy FIX session out and never changes a strategy's own state.
- Resume needs the same or a wider scope than the kill. Admin > pm (managed portfolios) > trader (own).
- Every kill, resume and limit trip writes one `risk_event` row with the actor.
- Money limits are in the portfolio `base_currency`. No FX. A portfolio without one skips money limits.
- Oms-schema tables are unprefixed, in `db/migrations/ods/oms/`. Next free numbers: oms `0086`, `0087` (last is `0085`). `public` needs none (last is `0035`).
- Code comments: short, plain, ASD-STE100 style. UI: shadcn/ui and the app theme only.
- Single user, prerelease: no compat shims. Public repo: no references to the user's servers.
- Commit per task, conventional commits.

## Review Focus

1. A losing position with no new orders must still trip the daily-loss limit (watcher runs on marks and fills). -> Task 3 `watcher_trips_on_a_mark_with_no_new_order`.
2. A manual resume after a daily-loss trip must not re-trip at once, and must not hide the next day's loss. -> Task 3 `resume_waives_the_limit_until_next_utc_day`.
3. Strictest state wins and no path skips the gate (manual, strategy, flatten); a reducing order passes `Reducing`, an exposure-raising order does not. -> Task 1 `strictest_of_three_states_wins`, Task 2 `halted_portfolio_refuses_a_manual_order`.
4. Kill with flatten: the flatten orders must survive the cancel-all and the final `Halted`. -> Task 4 `kill_with_flatten_cancels_first_and_keeps_flatten_orders`.
5. Scope leaks: a trader or pm must not halt, cancel or resume beyond their scope, and a pm must not resume an admin kill. -> Task 5 `trader_cannot_use_a_wider_scope`, `pm_cannot_resume_an_admin_kill`.

---

### Task 1: Migration and pure portfolio risk rules

**Files:**
- Create: `db/migrations/ods/oms/0086_PORTFOLIO_RISK.sql`
- Modify: `crates/risk/src/types.rs`, `crates/risk/src/evaluate.rs`, `crates/risk/src/lib.rs`, `crates/risk/src/tests.rs`

**Interfaces:**
- Consumes: `risk::TradingState`, `risk::Reject` (types.rs).
- Produces (crates/risk):
  - `impl TradingState { pub fn strictest(self, other: TradingState) -> TradingState }`
  - `pub struct PortfolioLimits { pub max_daily_loss: Option<f64>, pub max_gross_exposure: Option<f64>, pub max_net_exposure: Option<f64>, pub max_open_orders: Option<u32> }` (Default, Copy)
  - `pub enum BreachAction { Reducing, Halted }`
  - `pub struct PositionNotional { pub position: f64, pub working_buy: f64, pub working_sell: f64 }` (signed money value of position, working buys, working sells, already x price x multiplier)
  - `pub struct PortfolioInput { pub limits: PortfolioLimits, pub positions: Vec<PositionNotional>, pub open_orders: u32, pub candidate: Option<(usize, f64)> }` (index into `positions`, signed notional of the new order)
  - `pub fn evaluate_portfolio(input: &PortfolioInput) -> Result<(), Reject>` (codes: `max_open_orders`, `max_gross_exposure`, `max_net_exposure`)
  - `pub fn daily_loss_breached(day_pnl: f64, max_daily_loss: Option<f64>) -> bool` (true when `day_pnl <= -max_daily_loss`)
- Migration produces: `portfolio.trading_state` (TEXT, default `'ACTIVE'`, CHECK like `risk_limits`), `portfolio.state_scope` (TEXT NULL: `'limit'|'manual'|'pm'|'admin'`), table `portfolio_limit` (`portfolio_id UUID PK -> portfolio`, three money limit columns NUMERIC NULL and `max_open_orders` INTEGER NULL, all with `> 0` CHECKs, `breach_action TEXT NOT NULL DEFAULT 'REDUCING'`, `loss_waived_on DATE NULL`, timestamps), table `principal_halt` (`principal_id UUID PK -> principal`, `halted_by UUID`, `halted_at`), table `risk_event` (`id UUID PK`, `at`, `actor_principal_id UUID NULL`, `action TEXT` in `kill|resume|limit_trip`, `scope TEXT`, `portfolio_id UUID NULL`, `target_principal_id UUID NULL`, `flatten BOOL`, `cancelled INT`, `detail TEXT`).

- [ ] **Step 1: Write failing tests** in `crates/risk/src/tests.rs`:
  - `strictest_of_three_states_wins`: all 9 pairs; `Halted` beats `Reducing` beats `Active`.
  - `open_orders_at_the_limit_refuse_one_more`: `max_open_orders=3`, `open_orders=3`, candidate present -> `Reject.code == "max_open_orders"`; `open_orders=2` -> Ok.
  - `gross_counts_working_orders_on_the_worse_side`: position 100, working_sell 0, working_buy 50, `max_gross=140` -> `max_gross_exposure`.
  - `net_uses_position_plus_buys_minus_sells`: two instruments (+100, -30) net 70, `max_net=60` -> `max_net_exposure`; `max_net=70` -> Ok.
  - `an_order_that_cuts_gross_is_never_refused`: gross already over the limit, candidate reduces it -> Ok.
  - `daily_loss_breach_is_at_or_below_minus_limit`: `(-100.0, Some(100.0))` true; `(-99.99, Some(100.0))` false; `(-1e9, None)` false.
  - `empty_limits_always_pass`.
- [ ] **Step 2: Run, expect fail (compile error, items missing):** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test -p risk`
- [ ] **Step 3: Implement** the signatures above in `types.rs` and `evaluate.rs`; re-export in `lib.rs`. Gross = sum over instruments of `max(|pos+wb|, |pos-ws|)`; net = sum of `pos+wb-ws`. Add the SQL migration. Keep the `guard.rs` `strictest` free fn as a thin call to the new method (delete it in Task 2).
- [ ] **Step 4: Run pass:** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test -p risk`
- [ ] **Step 5: Commit:** `feat(risk): portfolio limits rules and portfolio risk tables`

---

### Task 2: Order-entry gate for portfolio state, limits and halted people

**Files:**
- Modify: `src/risk_engine.rs`, `src/strategies/guard.rs`, `src/order_entry.rs`, `src/domain/orders/risk.rs`
- Create: `src/portfolio_risk.rs` (load and save `portfolio_limit`, portfolio state, `principal_halt`)

**Interfaces:**
- Consumes: Task 1 items; `RiskDataProvider` (`risk_config`, `exposure`), `RiskEngine::check_submit_at`, `strategies::guard::check`, `order_entry::submit`.
- Produces:
  - `portfolio_risk::PortfolioRisk { pub state: TradingState, pub limits: PortfolioLimits, pub base_currency: Option<String> }`
  - `portfolio_risk::load(conn: &mut PgConnection, portfolio_id: Uuid) -> Result<PortfolioRisk, sqlx::Error>`
  - `portfolio_risk::set_state(conn, portfolio_id, TradingState, scope: Option<&str>) -> Result<(), sqlx::Error>`
  - `portfolio_risk::principal_halted(conn, principal_id: Uuid) -> Result<bool, sqlx::Error>`
  - `RiskDataProvider::portfolio_risk(&mut self, portfolio_id: Uuid) -> Result<PortfolioRisk, sqlx::Error>` and `portfolio_exposure(&mut self, portfolio_id: Uuid) -> Result<(Vec<PositionNotional>, u32), sqlx::Error>` (one snapshot of positions, working orders and marks; when a gross or net limit is set and a position has no price, the order is refused with `no_price_for_exposure` unless it cuts exposure)
  - Reject code `principal_halted` ("you are halted: resume first") for a halted person.

- [ ] **Step 1: Write failing tests**
  - `src/risk_engine.rs` stub tests: `halted_portfolio_refuses_a_manual_order` (state Halted -> `RiskCheckError::Rejected`, code `trading_halted`), `reducing_portfolio_admits_a_reducing_order_and_refuses_a_growing_one`, `portfolio_state_stricter_than_instrument_state_wins`, `exposure_limit_without_a_price_refuses_a_growing_order` (code `no_price_for_exposure`), `no_portfolio_limit_row_passes`.
  - `src/strategies/guard.rs`: `strategy_order_in_halted_portfolio_is_refused` (strategy Active, portfolio Halted).
  - `src/order_entry.rs` (`#[ignore]`, DB): `a_halted_person_cannot_submit_but_another_can` (row in `principal_halt` -> `principal_halted`; other principal passes), `flatten_origin_passes_reducing_portfolio`.
- [ ] **Step 2: Run, expect fail:** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test halted_portfolio_refuses_a_manual_order` and `... cargo test strategy_order_in_halted_portfolio_is_refused` (missing items). DB: `OMS_TEST_DATABASE_URL=<throwaway> OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test a_halted_person_cannot_submit_but_another_can -- --ignored --skip real_docker`
- [ ] **Step 3: Implement.** In `check_submit_at` and `guard::check`: load `PortfolioRisk`, state = `instrument.strictest(portfolio).strictest(strategy)`, then `evaluate_portfolio` with the candidate notional. Run the existing per-instrument path unchanged after it. In `order_entry::submit`, refuse a halted `auth.principal_id` before the risk call (skip strategy principals: their halt is the strategy state). Delete the old `strictest` in `guard.rs`.
- [ ] **Step 4: Run pass:** the Step 2 commands, plus `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test risk_engine` and `... cargo test strategies::guard`.
- [ ] **Step 5: Commit:** `feat(oms): check portfolio state and limits on every order`

---

### Task 3: Daily-loss watcher

**Files:**
- Create: `src/risk_watch.rs`
- Modify: `src/main.rs` (spawn), `src/marks.rs` (poke), `src/execution.rs` (poke after a fill is booked), `src/alerts.rs` (new code `DAILY_LOSS`)

**Interfaces:**
- Consumes: `positions::totals` / `PortfolioTotals` (the dashboard Day P&L; find the loader with `graft callers totals`), `MarkStore`, `alerts::raise`, `portfolio_risk::{load,set_state}`, `risk::daily_loss_breached`.
- Produces:
  - `risk_watch::Poke` (clone-able handle, `fn poke(&self)`; wraps `tokio::sync::Notify`)
  - `risk_watch::run(state: AppState, poke: Poke)` (loop: wait for a poke or a 30 s tick, debounce 1 s, check every portfolio that has `max_daily_loss`)
  - `risk_watch::check_portfolio(state: &AppState, portfolio_id: Uuid, today: NaiveDate) -> Result<Option<TradingState>, sqlx::Error>` (returns the new state if it tripped)
  - `portfolio_risk::waive_loss_today(conn, portfolio_id, today: NaiveDate)`
  - Alert code `alerts::DAILY_LOSS` (one per portfolio per UTC day).

- [ ] **Step 1: Write failing tests**
  - `watcher_trips_on_a_mark_with_no_new_order` (`#[ignore]`, DB): long position, prev close known, set a low mark, call `check_portfolio` -> state `Reducing`, one `risk_event` (`limit_trip`), one alert.
  - `breach_action_halted_sets_halted`.
  - `a_trip_never_loosens_a_halted_portfolio` (already Halted, action Reducing -> stays Halted).
  - `resume_waives_the_limit_until_next_utc_day`: trip, resume (sets `loss_waived_on=today`), check again -> no trip; check with `today+1` and still losing -> trips.
  - `unpriced_positions_do_not_trip` (day P&L missing is not a loss).
  - `no_base_currency_skips_the_check`.
  - Unit (no DB): `mark_set_pokes_the_watcher`.
- [ ] **Step 2: Run, expect fail:** `OMS_TEST_DATABASE_URL=<throwaway> OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test risk_watch -- --ignored --skip real_docker` (missing module); unit: `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test mark_set_pokes_the_watcher`.
- [ ] **Step 3: Implement** as above. Day P&L is the base-currency `day_pnl` of the totals, the same number the Positions page shows. Raise the alert with a dedupe key `daily_loss:<portfolio>:<utc date>`. Poke from `MarkStore::set`/`set_at` (cheap, no await) and after a booked fill.
- [ ] **Step 4: Run pass:** the Step 2 commands.
- [ ] **Step 5: Commit:** `feat(risk): daily loss watcher on marks and fills`

---

### Task 4: Kill and resume core

**Files:**
- Create: `src/risk_kill.rs`
- Modify: `src/strategies/control.rs` (share the cancel and flatten loops; no behaviour change), `src/main.rs` (mod)

**Interfaces:**
- Consumes: `control::cancel_open`-style cancel (without session logout), `control::flatten_order`, `order_entry::submit` with the flatten origin, `portfolio_risk`, `risk_event`.
- Produces:
  - `pub enum KillScope { Own, Managed, All }`
  - `pub struct Actor { pub principal_id: Uuid, pub is_admin: bool }`
  - `pub struct KillReport { pub cancelled: u32, pub cancel_failures: Vec<String>, pub flatten_sent: u32, pub halted_portfolios: Vec<Uuid>, pub halted_principal: Option<Uuid> }`
  - `pub async fn kill(state: &AppState, actor: &Actor, scope: KillScope, flatten: bool) -> Result<KillReport, ApiError>`
    - Own: insert `principal_halt`, cancel open orders of `order_state.principal_id = actor`. Flatten refused (`400 flatten_needs_portfolio_scope`).
    - Managed: portfolios where the actor has `manage` access (`portfolio_access` view); set state `Halted`, scope `pm`; cancel all open orders in them.
    - All (admin only): every portfolio, scope `admin`; cancel all open orders on every venue.
    - Flatten: set `Reducing`, cancel, send flatten orders, set `Halted`.
  - `pub enum ResumeTarget { Portfolio(Uuid), Principal(Uuid), All }`
  - `pub async fn resume(state: &AppState, actor: &Actor, target: ResumeTarget) -> Result<(), ApiError>` (403 if the actor's scope is narrower than `state_scope`; sets `Active`, clears `state_scope`, deletes `principal_halt`, and for a `limit` trip calls `waive_loss_today`; writes `risk_event`).
  - `pub fn can_resume(actor: &Actor, manages: bool, state_scope: Option<&str>) -> bool` (pure)

- [ ] **Step 1: Write failing tests**
  - Pure: `can_resume_follows_scope_width` (admin any; pm resumes `pm`,`limit`,`manual` only if manages; pm not `admin`; trader neither).
  - DB (`#[ignore]`): `kill_all_halts_every_portfolio_and_cancels_every_open_order`, `kill_managed_touches_only_managed_portfolios`, `kill_own_cancels_only_own_orders_and_halts_the_person`, `kill_with_flatten_cancels_first_and_keeps_flatten_orders`, `kill_leaves_strategy_sessions_and_state_alone`, `kill_writes_one_risk_event_with_the_actor`, `own_scope_refuses_flatten`, `resume_writes_a_risk_event`.
- [ ] **Step 2: Run, expect fail:** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test can_resume_follows_scope_width`; DB: `OMS_TEST_DATABASE_URL=<throwaway> OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test risk_kill -- --ignored --skip real_docker`
- [ ] **Step 3: Implement** the signatures above. Cancel failures are collected, never abort the kill: the halt is set first, then cancels run.
- [ ] **Step 4: Run pass:** the Step 2 commands.
- [ ] **Step 5: Commit:** `feat(risk): scoped kill and manual resume`

---

### Task 5: HTTP API and authorization

**Files:**
- Create: `src/risk_api.rs`, `db/migrations/ods/oms/0087_RISK_PERMISSIONS.sql`
- Modify: `src/main.rs` (routes + OpenAPI list), `src/authz.rs` (new `Permission`s), `src/limits_api.rs` (portfolio limit routes), `src/authz_schema_tests.rs`; check `clients/python/` with `graft grep "risk-limits"` and add the routes only if the client lists limits.

**Interfaces:**
- Consumes: Task 4 `kill`/`resume`, `authz::require`, `authz::require_grant(GrantKey::LimitsSet)`, `limits_api` audit pattern.
- Produces routes:
  - `POST /risk/kill` body `{ scope: "own"|"managed"|"all", flatten: bool }` -> `KillReport`
  - `POST /risk/resume` body `{ portfolio_id?: Uuid, principal_id?: Uuid, all?: bool }` -> 204
  - `GET /risk/status` -> `{ portfolios: [{ portfolio_id, code, state, state_scope }], halted_principals: [{ principal_id, halted_at }], events: [last 20 risk_event] }` (rows limited to what the caller may see)
  - `GET /admin/portfolio-limits` and `PUT /admin/portfolio-limits/{portfolio_id}` (body: the four limits, `breach_action`, `trading_state`; `LimitsSet` grant plus `manage` access; audited like `put_limit`)
- Migration 0087: `role_permission` rows `risk.kill_own` (trader, pm), `risk.kill_managed` (pm), `risk.resume` (trader, pm). Admin has no role row: admin skips grants (see `admin_skips_grants_not_access`) and is the only `All` scope.
- `Permission::{KillOwn, KillManaged, Resume}` with `as_str()` matching the seeded strings.

- [ ] **Step 1: Write failing tests**
  - `src/authz.rs`: extend `permission_strings_match_seeded_roles` for the 3 new strings.
  - `src/risk_api.rs` (`#[ignore]`, DB): `trader_cannot_use_a_wider_scope` (trader with `managed` or `all` -> 403), `pm_cannot_kill_all`, `viewer_cannot_kill`, `admin_kill_all_is_allowed`, `pm_cannot_resume_an_admin_kill`, `pm_resumes_a_daily_loss_trip_on_a_managed_portfolio`, `status_hides_portfolios_the_caller_cannot_see`, `bad_body_is_400`, `strategy_token_gets_403`.
  - `src/limits_api.rs`: `portfolio_limit_put_is_audited_and_needs_limits_set`, `negative_limit_is_400`.
- [ ] **Step 2: Run, expect fail:** `OMS_TEST_DATABASE_URL=<throwaway> OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test risk_api -- --ignored --skip real_docker`; `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test permission_strings_match_seeded_roles`
- [ ] **Step 3: Implement** handlers with `#[utoipa::path]` like `kill_strategy`; register them in the `main.rs` OpenAPI and router lists. Map `Actor.is_admin` from the existing admin check.
- [ ] **Step 4: Run pass:** the Step 2 commands, plus `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test authz_schema`
- [ ] **Step 5: Commit:** `feat(api): risk kill, resume, status and portfolio limit routes`

---

### Task 6: Web: Kill button, resume, portfolio limits

**Files:**
- Create: `clients/web/src/components/risk/KillButton.tsx`, `clients/web/src/components/risk/RiskStatus.tsx`, `clients/web/src/risk.ts` (API hooks and types), `clients/web/src/risk.test.ts`
- Modify: the app header/layout component with the account menu (find with `graft ask "app header layout user menu" --source`), `clients/web/src/pages/admin/RiskLimits.tsx`

**Interfaces:**
- Consumes: Task 5 routes; `useSession`, `hasGrant`, `CrudResource` (existing patterns).
- Produces:
  - `risk.ts`: `killScopes(me): ("own"|"managed"|"all")[]` (admin: all three; pm: own, managed; trader: own; viewer: none), `useRiskStatus()`, `useKill()`, `useResume()`.
  - `KillButton`: red `Button` (`variant="destructive"`) opens a shadcn `AlertDialog`. It has a scope `Select`, an "Also flatten positions" `Checkbox` (disabled for scope `own`) and text naming what will happen. Confirm is a second, destructive click.
  - `RiskStatus`: a shadcn `Table` of halted portfolios and people with a Resume `Button` (only if the caller may resume) and the last events.
  - `RiskLimits.tsx`: a second `CrudResource` "Portfolio limits" on `/admin/portfolio-limits` with the four limits, breach action and trading state. The per-instrument table stays.

- [ ] **Step 1: Write failing tests** in `clients/web/src/risk.test.ts`: `trader_sees_only_own_scope`, `pm_sees_own_and_managed`, `admin_sees_all_three`, `flatten_is_off_for_own_scope`, `viewer_gets_no_kill_button`.
- [ ] **Step 2: Run, expect fail:** `cd clients/web && npx vitest run src/risk.test.ts`
- [ ] **Step 3: Implement** `risk.ts`, the two components, header wiring and the new Admin section. Plain labels. Confirm text: "Cancel N open orders and halt <scope>. Strategy sessions stay connected."
- [ ] **Step 4: Run pass:** `cd clients/web && npx vitest run src/risk.test.ts && npm run build`
- [ ] **Step 5: Commit:** `feat(web): kill button, resume control and portfolio limits`

---

### Task 7: Docs page

**Files:**
- Create: `docs-site/src/content/docs/trade/risk-and-kill.md`
- Modify: `docs-site/astro.config.mjs` (sidebar, next to `trade/strategies`), `docs-site/src/content/docs/changelog.md`, `docs/contributing/architecture.md` ("Where things live" rows for portfolio risk and kill)

**Interfaces:**
- Consumes: the shipped behaviour of Tasks 1-6.
- Produces: a docs page with sections: Trading states, Portfolio limits (the four, base currency, daily loss = Day P&L), The Kill button (three scopes, flatten, what keeps running), Resume rules, Audit log.

- [ ] **Step 1: Write failing check:** the docs-site test that lists sidebar pages (see `docs-site/test/`) must name `trade/risk-and-kill`. Add that expectation first.
- [ ] **Step 2: Run, expect fail:** `cd docs-site && npm test`
- [ ] **Step 3: Write** the page (short, plain words, user-facing, no server names), the sidebar entry, the changelog line and the architecture rows. Cut a release when this ships: docs publish on push to main, users install the latest release.
- [ ] **Step 4: Run pass:** `cd docs-site && npm test && npm run build`
- [ ] **Step 5: Commit:** `docs(site): risk limits and kill switch page`
