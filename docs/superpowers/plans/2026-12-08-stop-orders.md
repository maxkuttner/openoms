# Stop orders and contingencies Implementation Plan

> For agentic workers: do the tasks in order. Task 3 must be green before Task 4 starts.
> Steps use checkbox (`- [ ]`) syntax.

**Goal:** Stop and stop-limit orders (native), synthetic and trailing stops (OMS-held), bracket and OCO, an Advanced order ticket, and a docs page.

**Architecture:** Each connector declares the order types it holds natively (`Manifest.native_order_types`).
`order_entry::placement` decides `Native`, `Synthetic` or `Refused`. A synthetic stop is the order row in status `armed`.
`src/stop_watch.rs` (woken by its own mark `Poke`) turns a fired stop into a market order through the normal route path.
Contingency is `order_state.contingency` plus `parent_order_id`. The fill transaction cancels the sibling.

**Tech Stack:** Rust (axum, sqlx, tokio), Postgres, `crates/gateway` connectors, React + TypeScript + shadcn/ui, Astro docs-site.

**Spec:** `docs/superpowers/specs/2026-12-08-stop-orders-design.md`

## Global Constraints

- Test commands. Build needs `export OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)`.
  - Unit: `cargo test --bin oms <filter>` and `cargo test -p gateway <filter>`.
  - DB tests are `#[ignore]`. Run them only on a throwaway DB:
    `OMS_TEST_DATABASE_URL=<throwaway url> cargo test --bin oms <filter> -- --ignored --skip real_docker`.
  - Every test pool comes from `strategies::test_support::dev_pool()`. Never read `.env`. Never use the `.env` database.
- Migrations: next free number in `db/migrations/ods/oms/` is 0088. This plan adds 0088, 0089, 0090.
  Update the count in `src/setup/database/assets.rs` (`embeds_every_migration`, now 88): 89 after Task 1, 90 after Task 4, 91 after Task 7.
- Gateway has no DB and never simulates an order type. The synthetic path lives in `src/`, not `crates/gateway`.
  `boundary_tests::central_files_name_no_connector` must stay green: no connector names in central files.
- Lock order for any new risk path: portfolio row `FOR SHARE`, then advisory lock, then `risk_limits` row. Reuse `check_submit`; do not re-implement.
- Marks: use `MAX_MARK_AGE` (`src/strategies/guard.rs`, 30 s). Use `MarkStore::get` (two-sided only).
- Single user, prerelease: no compat shims, no old-shape fallbacks. Comments short and plain (ASD-STE100).
- Commit after each task. Conventional commits. Run `graft build` after Tasks 3, 6, 8.
- Before each commit: `cargo fmt --check`, clippy as CI runs it, and the task's tests.

## Review Focus

The five likeliest failures. Each has a pinning test.

1. **A stop fires on a stale, one-sided or pre-arm mark.**
   `stops::tests::decide_holds_on_stale_mark`, `decide_holds_on_mark_older_than_arming` (Task 5);
   `armed_stop_does_not_fire_until_a_fresh_mark_after_restart` (Task 6).
2. **Double trigger** (two passes, or a pass racing a cancel): two market orders, double position.
   `trigger_twice_routes_once`, `trigger_loses_to_a_cancel` (Task 6).
3. **OCO or bracket: both legs fill, or the sibling survives a fill.**
   `fill_cancels_armed_sibling_in_the_fill_tx`, `a_rolled_back_fill_leaves_the_sibling_armed`,
   `second_fill_after_sibling_cancel_is_booked_and_alerted` (Task 7).
4. **A restart loses a stop**, or re-fires one already triggered.
   `armed_stop_fires_after_restart`, `triggered_stop_is_not_rearmed_after_restart` (Task 6).
5. **A native stop the venue rejects** is left open or shown as live.
   `a_venue_stop_reject_books_a_reject` (Task 3), `placement_refuses_what_no_path_can_take` (Task 2).

Also pinned: trigger-time risk refusal (`trigger_into_halted_portfolio_cancels_with_reason`, Task 6),
kill cancels armed stops (`kill_cancels_armed_stops`, Task 4), one `Notify` shared by two watchers losing a wakeup (`mark_set_pokes_both_watchers`, Task 6).

---

## Step 1: native stop and stop-limit

### Task 1: Types, `stop_price` column, manifest field

**Files:**
- Modify: `src/domain/orders/state.rs`, `commands.rs`, `events.rs`, `invariants.rs`, `aggregate.rs`, `fixtures.rs`
- Modify: `src/models.rs`, `src/handlers.rs` (`parse_order_type`, order rows), `src/order_events.rs` (event text), `src/order_entry.rs` (`insert_order_state`, `STATE_COLUMNS`, `state_from_row`)
- Modify: `crates/gateway/src/runtime.rs`, `crates/gateway/src/adapter.rs`, `crates/gateway/src/connectors/mod.rs`, every connector `MANIFEST`
- Create: `db/migrations/ods/oms/0088_ORDER_STOP_PRICE.sql`
- Modify: `src/setup/database/assets.rs` (88 -> 89)

**Interfaces:**
```rust
// src/domain/orders/state.rs
pub enum OrderType { Market, Limit, Stop, StopLimit }   // as_str: "market" "limit" "stop" "stop_limit"
pub struct OrderAggregateState { /* ... */ pub stop_price: Option<f64> }
// commands.rs / events.rs: SubmitOrder and OrderSubmitted gain `stop_price: Option<f64>`
// invariants.rs
pub fn validate_priced_submit(quantity: f64, order_type: OrderType, limit_price: Option<f64>,
                              stop_price: Option<f64>, spread_price: bool) -> Result<(), CommandRejection>
// models.rs: SubmitOrderRequest { ..., stop_price: Option<f64> }
// crates/gateway/src/runtime.rs
pub enum OrderType { Limit, Market, Stop, StopLimit }
pub struct OrderIntent { /* ... */ pub stop_price: Option<f64> }
// crates/gateway/src/adapter.rs
pub struct BrokerOrderRequest { /* ... */ pub stop_price: Option<f64> }   // order_type: "market"|"limit"|"stop"|"stop_limit"
// crates/gateway/src/connectors/mod.rs
pub struct Manifest { /* ... */ pub native_order_types: &'static [crate::runtime::OrderType] }
pub const MARKET_LIMIT: &[crate::runtime::OrderType] = &[OrderType::Market, OrderType::Limit];
```
```sql
-- 0088: order_state.stop_price. NULL for market and limit.
ALTER TABLE order_state ADD COLUMN stop_price NUMERIC CHECK (stop_price IS NULL OR stop_price > 0);
```

- [ ] Write failing tests in `src/domain/orders/invariants.rs`:
  `stop_needs_a_positive_stop_price`, `stop_limit_needs_stop_and_limit_price`, `market_and_limit_refuse_a_stop_price`.
- [ ] Run: `cargo test --bin oms domain::orders::invariants` -> FAIL (compile error: no `Stop` variant).
- [ ] Implement the enum variants, field and validation. Fix every `match` on `OrderType` the compiler reports (do not add `_ =>` arms).
- [ ] Write migration 0088. `order_state.order_type` has no CHECK today (0007); confirm with `grep -rn order_type db/migrations`. Add `stop_price` to `STATE_COLUMNS`, `insert_order_state` and `state_from_row`.
- [ ] Add `native_order_types` to `Manifest` and set `MARKET_LIMIT` on every connector (stops come in Task 3).
- [ ] Add DB test `stop_price_round_trips_through_order_state` (`#[ignore]`, `src/order_entry.rs` tests): insert a stop row, read it back with `state_from_row`.
- [ ] Run: `cargo test --bin oms domain::orders`, `cargo test -p gateway`, `cargo test --bin oms embeds_every_migration` -> PASS.
  Run the DB test with the ignored command in Global Constraints -> PASS.
- [ ] Commit: `feat(orders): stop and stop-limit order types and stop_price`.

### Task 2: Order entry gate and risk reference price

**Files:**
- Modify: `src/order_entry.rs` (`submit_inner`, new `placement`), `src/risk_engine.rs` (`check_submit`), `src/handlers.rs` (venue list output)
- Check: `src/strategies/guard.rs` price band. A stop price is not a limit price; the band must not read it as one.

**Interfaces:**
```rust
// src/order_entry.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement { Native, Synthetic, Refused }
/// Market and limit: always Native. Stop-limit: Native or Refused.
/// Stop: Native, else Synthetic once Task 4 lands (Refused until then).
pub fn placement(broker_code: &str, order_type: OrderType) -> Placement
// src/risk_engine.rs
fn order_price(cmd: &SubmitOrder, mark: Option<f64>) -> Option<f64>   // limit_price, else stop_price, else mark
```
The venue listing gains `native_order_types: Vec<String>` per venue (find the handler with `graft callers offered_venues`).

- [ ] Failing unit tests (`src/order_entry.rs` tests): `placement_native_when_manifest_lists_it`,
  `placement_refuses_what_no_path_can_take` (stop-limit on a venue whose manifest lacks it), `placement_market_and_limit_are_native_everywhere`.
- [ ] Failing DB tests: `stop_on_unsupported_venue_is_422_and_leaves_no_order` and `stop_price_is_the_risk_reference_price`
  (a sell stop at 100 x 10 breaches a `max_order_notional` of 500 and is refused; without a reference price the check would be skipped).
- [ ] Run: `cargo test --bin oms order_entry::tests::placement` -> FAIL (`placement` missing).
- [ ] Implement `placement`, call it in `submit_inner` next to `connector_trades`, return 422 `"{BROKER} does not hold stop orders"` for `Refused`.
  Pass the stop price as `order_price` in `check_submit`. Expose `native_order_types` in the venue listing.
- [ ] Run unit and ignored tests -> PASS.
- [ ] Commit: `feat(order-entry): gate order types by manifest, price stops for risk`.

### Task 3: Native stops in IBKR TWS, Alpaca and Binance

**Files:**
- Modify: `crates/gateway/src/connectors/ibkr_tws/client.rs` (`OrderKind`), `ibkr_tws/adapter.rs` (`parse_kind` L276, status mapping near L457), `ibkr_tws/mod.rs` (manifest)
- Modify: `crates/gateway/src/connectors/alpaca/adapter.rs` (`submit_order` L288, parser L501), `alpaca/mod.rs`
- Modify: `crates/gateway/src/connectors/binance/adapter.rs` (`submit_order` L247, order parser), `binance/mod.rs`
- Create: `binance/testdata/order_stop_limit_rejected.json`, `alpaca/testdata/order_stop.json`
- Modify: `crates/gateway/src/connectors/testdata/venues.json` (golden), `src/order_entry.rs` tests, `docs/contributing/adding-a-connector.md`

**Interfaces:**
```rust
// ibkr_tws/client.rs
pub enum OrderKind { Mkt, Lmt(f64), Stp(f64), StpLmt { stop: f64, limit: f64 } }
// manifests
// IBKR_TWS, ALPACA: native_order_types = &[Market, Limit, Stop, StopLimit]
// BINANCE:          native_order_types = &[Market, Limit, StopLimit]   // STOP_LOSS_LIMIT
```
Binance stop-limit params: `type=STOP_LOSS_LIMIT`, `stopPrice`, `price`, `timeInForce` (the venue requires it; default GTC).
Alpaca: `type=stop|stop_limit`, `stop_price`, `limit_price`. IBKR: `STP` / `STP LMT`, `auxPrice` is the stop.

- [ ] Failing tests, with saved responses: `ibkr_tws::adapter::tests::stop_maps_to_stp`, `stop_limit_maps_to_stp_lmt`;
  `alpaca::adapter::tests::stop_request_body_has_stop_price`; `binance::adapter::tests::stop_limit_params_are_stop_loss_limit`;
  `*::tests::open_stop_order_parses_back_to_stop` (so recon does not read a stop as a limit).
- [ ] Failing tests (Review Focus 5): gateway `binance::adapter::tests::stop_limit_reject_is_a_broker_rejection_not_a_network_error`
  (saved JSON, code -2021), and `#[ignore]` `a_venue_stop_reject_books_a_reject` in `src/order_entry.rs`: a fake adapter returns
  `BrokerError::BrokerRejected("Order would immediately trigger")`; the order ends `rejected` with that reason, has no `external_order_id`, and no open order is left.
- [ ] Run: `cargo test -p gateway stop` -> FAIL (unsupported order type).
- [ ] Implement the three adapters. Keep `other => NotConfigured` for anything else. Update manifests and the `venues.json` golden. List `native_order_types` in the manifest step of `adding-a-connector.md`.
- [ ] Run: `cargo test -p gateway`, `cargo test --bin oms boundary_tests` and the ignored tests -> PASS.
- [ ] Commit: `feat(gateway): native stop and stop-limit on IBKR TWS, Alpaca and Binance`.
- [ ] **Release point 1.** `cargo test --workspace` and the full ignored suite are green. Do not start Task 4 before this.

---

## Step 2: synthetic stops and trailing stops

### Task 4: Armed status, placement, cancel and kill

**Files:**
- Create: `db/migrations/ods/oms/0089_SYNTHETIC_STOPS.sql`
- Modify: `src/domain/orders/state.rs`, `events.rs`, `aggregate.rs`, `invariants.rs`, `src/order_events.rs`
- Modify: `src/order_entry.rs` (`submit_inner`, `cancel_checked`, `placement`), `src/risk_kill.rs` (`OPEN`)
- Modify: `src/setup/database/assets.rs` (89 -> 90), `src/reconciler.rs` and every open-order query (`graft grep "'submitted', 'routed'"`)

**Interfaces:**
```rust
// state.rs
pub enum OrderType { Market, Limit, Stop, StopLimit, TrailingStop }   // "trailing_stop"
pub enum OrderStatus { /* ... */ Armed }                              // "armed": open, held by the OMS
pub struct OrderAggregateState { /* ... */ pub synthetic: bool, pub trail_amount: Option<f64>,
                                 pub trail_percent: Option<f64>, pub trail_ref: Option<f64>,
                                 pub armed_at: Option<DateTime<Utc>> }
// events.rs
OrderDomainEvent::StopArmed { armed_at: DateTime<Utc> }
// order_entry.rs: placement() now returns Synthetic for Stop and TrailingStop when not native
```
```sql
-- 0089
ALTER TABLE order_state
  ADD COLUMN synthetic     BOOLEAN NOT NULL DEFAULT false,
  ADD COLUMN trail_amount  NUMERIC CHECK (trail_amount  IS NULL OR trail_amount  > 0),
  ADD COLUMN trail_percent NUMERIC CHECK (trail_percent IS NULL OR (trail_percent > 0 AND trail_percent < 100)),
  ADD COLUMN trail_ref     NUMERIC,
  ADD COLUMN armed_at      TIMESTAMPTZ,
  ADD CONSTRAINT order_state_one_trail CHECK (trail_amount IS NULL OR trail_percent IS NULL);
CREATE INDEX idx_order_state_armed ON order_state(instrument_id) WHERE status = 'armed';
```

- [ ] Failing tests: `aggregate::tests::armed_order_can_be_canceled`, `armed_order_ignores_fills`, `trailing_needs_exactly_one_of_amount_or_percent`, `synthetic_stop_must_be_gtc`.
- [ ] Failing DB tests: `synthetic_stop_is_stored_armed_and_never_routed` (no `external_order_id`; the fake adapter saw 0 submits),
  `synthetic_stop_runs_risk_at_placement` (halted portfolio: rejected, nothing stored as armed),
  `cancel_armed_stop_is_local` (status `canceled`, no adapter call), `kill_cancels_armed_stops` (kill scope all: the row is `canceled` and the reason names the kill).
- [ ] Run: `cargo test --bin oms domain::orders` -> FAIL (no `Armed`).
- [ ] Implement. In `submit_inner`, for `Placement::Synthetic`: run the same TX1 risk gate, insert with `status = 'armed'`, `synthetic = true`, `armed_at = now()`, append `StopArmed`, skip `route_stored`.
  Force TIF `gtc`; refuse others with 422. Add `'armed'` to `risk_kill::OPEN` and to every open-order query (max open orders, blotter filters).
  Check that `reconciler` and recon never treat `armed` as "submitted but unrouted".
- [ ] Run unit and ignored tests -> PASS. `cargo test --bin oms embeds_every_migration` (90).
- [ ] Commit: `feat(orders): synthetic stops stored as armed orders`.

### Task 5: Pure stop logic (trigger and trailing)

**Files:**
- Create: `src/stops.rs` (pure: no I/O, no clock). Add `mod stops;` to `src/main.rs`.

**Interfaces:**
```rust
pub struct StopSpec {
    pub side: OrderSide, pub stop_price: f64,
    pub trail_amount: Option<f64>, pub trail_percent: Option<f64>,
    pub trail_ref: Option<f64>,                // best price seen since arming
    pub armed_at: DateTime<Utc>,
}
pub struct Quote { pub bid: f64, pub ask: f64, pub ts: DateTime<Utc> }
#[derive(Debug, PartialEq)]
pub enum Decision { Hold, Fire { at: f64 }, Move { stop_price: f64, trail_ref: f64 } }
pub fn decide(spec: &StopSpec, quote: Option<&Quote>, now: DateTime<Utc>) -> Decision
```
Rules: no quote, `bid <= 0`, `ask <= 0`, `ask < bid`, non-finite, `now - ts > MAX_MARK_AGE`, `ts < armed_at`, or `ts > now + 5 s` -> `Hold`.
A sell fires when `bid <= stop`. A buy fires when `ask >= stop`. A trailing stop ratchets first and never fires on the pass that moves it.
Sell trail: `trail_ref = max(trail_ref, bid)`, stop = `trail_ref - amount` or `trail_ref * (1 - pct/100)`. Buy mirrors this with `ask` and `min`. The stop never moves against the position.

- [ ] Failing tests (Review Focus 1): `decide_holds_on_stale_mark`, `decide_holds_on_mark_older_than_arming`, `decide_holds_on_one_sided_or_crossed_mark`,
  `decide_holds_on_future_dated_mark`, `sell_fires_at_or_below_stop_on_the_bid`, `buy_fires_at_or_above_stop_on_the_ask`,
  `trailing_sell_ratchets_up_only`, `trailing_sell_does_not_move_down_on_a_falling_bid`, `trailing_buy_ratchets_down_only`,
  `trailing_percent_matches_amount_math`, `trailing_moves_before_it_fires`.
- [ ] Run: `cargo test --bin oms stops::` -> FAIL (module missing).
- [ ] Implement `decide` (about 60 lines, `match` on side).
- [ ] Run -> PASS.
- [ ] Commit: `feat(stops): pure trigger and trailing rules`.

### Task 6: The stop watcher, trigger and restart

**Files:**
- Create: `src/stop_watch.rs`
- Modify: `src/main.rs` (spawn next to `risk_watch::supervise`, L1678), `src/event_bus.rs`, `src/marks.rs`, `src/app_state.rs` (L153)
- Modify: `src/order_entry.rs` (extract `risk_gate`, add `trigger_stop`), `src/domain/orders/events.rs`, `aggregate.rs`, `src/order_events.rs`

**Interfaces:**
```rust
// src/marks.rs
impl MarkStore { pub fn with_pokes(pokes: Vec<Poke>) -> Self }   // replaces with_poke; each set pokes every Poke
// src/event_bus.rs
impl EventBus { pub fn stop_poke(&self) -> &Poke }
// src/order_entry.rs
pub(crate) async fn risk_gate(tx: &mut sqlx::PgConnection, state: &AppState, auth: &AuthContext,
                              portfolio_id: Uuid, cmd: &SubmitOrder, origin: &Origin) -> Result<(), RiskCheckError>
pub(crate) enum TriggerOutcome { Routed(Uuid), Canceled { reason: String }, AlreadyDone }
pub async fn trigger_stop(state: &AppState, order_id: Uuid, fired_at: f64) -> Result<TriggerOutcome, ApiError>
// src/stop_watch.rs
pub async fn supervise(state: AppState, poke: Poke)     // same shape as risk_watch::supervise
pub async fn pass(state: &AppState, now: DateTime<Utc>) -> Result<usize, sqlx::Error>   // returns stops fired
// events.rs
OrderDomainEvent::StopMoved { previous: f64, new: f64 }
OrderDomainEvent::StopTriggered { at_price: f64 }
```
`trigger_stop`, one transaction: `SELECT ... WHERE order_id = $1 FOR UPDATE`; if status is not `armed`, return `AlreadyDone`.
Run `risk_gate` (same lock order). On refusal: cancel locally with reason `"stop not sent: {risk message}"`, outcome `Canceled`.
On pass: append `StopTriggered`, set `order_type = 'market'` and `status = 'submitted'` (keep `stop_price` for history), commit, then `route_stored` as TX2 of a normal submit.
`pass` reads `armed` rows with `release_on_fill = false` (column from Task 7; until then, all armed rows), calls `stops::decide` with `state.marks().get(id)`,
applies `Move` through the order engine, calls `trigger_stop` on `Fire`. The first `pass` runs at once at boot, before the first wait.

- [ ] Failing unit test: `marks::tests::mark_set_pokes_both_watchers` (two `Poke`s, one `set`, both notified).
- [ ] Failing DB tests in `src/stop_watch.rs` (`dev_pool()` and the fake adapter used by the `order_entry` tests; find it with `graft callers route_stored`):
  `pass_fires_a_sell_stop_on_a_fresh_bid_and_routes_a_market_order` (the adapter got one `market` request, the order is `routed`),
  `trigger_twice_routes_once` (two concurrent `trigger_stop`; adapter count 1; one returns `AlreadyDone`),
  `trigger_loses_to_a_cancel` (cancel first: `trigger_stop` is `AlreadyDone`, adapter count 0),
  `trigger_into_halted_portfolio_cancels_with_reason` (halted after arming: status `canceled`, reason contains "halted", adapter count 0),
  `trigger_in_reducing_allows_a_reducing_stop`,
  `armed_stop_fires_after_restart` (build a fresh `AppState` and `MarkStore` over the same DB; a fresh mark fires it),
  `armed_stop_does_not_fire_until_a_fresh_mark_after_restart` (a fresh state has no marks: `pass` fires 0),
  `triggered_stop_is_not_rearmed_after_restart` (a `routed` ex-stop is not read by `pass`),
  `pass_ratchets_a_trailing_sell_and_writes_one_stop_moved_event`,
  `a_stale_mark_fires_nothing` (mark `ts` 31 s old, stop crossed: status stays `armed`).
- [ ] Run: `cargo test --bin oms stop_watch` -> FAIL (module missing). Ignored form: add `-- --ignored --skip real_docker` and `OMS_TEST_DATABASE_URL`.
- [ ] Implement. Replace `MarkStore::with_poke` and its caller in `app_state.rs`; the risk watcher keeps its own `Poke`.
  `main.rs`: `tokio::spawn(stop_watch::supervise(state.clone(), state.event_bus().stop_poke().clone()))`.
  Extract `risk_gate` from `submit_inner` without changing behaviour (the existing `order_entry` ignored tests guard it).
  Wake on tick (30 s) or poke, then wait 1 s, as `risk_watch::run` does.
- [ ] Run unit tests, then all `order_entry`, `risk_watch`, `risk_kill` and `stop_watch` ignored tests -> PASS.
- [ ] Commit: `feat(stops): watcher, trigger and restart for synthetic stops`.
- [ ] **Release point 2.** `cargo test --workspace` and the full ignored suite are green.

---

## Step 3: bracket and OCO

### Task 7: Contingency, OMS-linked

**Files:**
- Create: `db/migrations/ods/oms/0090_ORDER_CONTINGENCY.sql`, `src/contingency.rs`
- Modify: `src/execution.rs` (`apply_once`, the fill transaction), `src/order_entry.rs` (`cancel_checked` roll-leg rule near L1313, `submit_contingent`), `src/risk_kill.rs` (L181, L189 `parent_order_id IS NULL` filters), `src/models.rs`, `src/handlers.rs`, `src/stop_watch.rs`, `src/main.rs`, `src/setup/database/assets.rs` (90 -> 91)

**Interfaces:**
```sql
-- 0090
ALTER TABLE order_state
  ADD COLUMN contingency     TEXT CHECK (contingency IN ('bracket', 'oco')),
  ADD COLUMN release_on_fill BOOLEAN NOT NULL DEFAULT false;
CREATE INDEX idx_order_state_parent ON order_state(parent_order_id) WHERE parent_order_id IS NOT NULL;
```
```rust
// src/models.rs
pub struct SubmitOrderRequest { /* ... */ pub contingency: Option<ContingencyRequest> }
pub enum ContingencyRequest {
    Bracket { take_profit: f64, stop_loss: f64, stop_limit: Option<f64> },   // prices of the two exit legs
    Oco { other: Box<SubmitOrderRequest> },                                   // the second order
}
// src/contingency.rs
pub struct SiblingCancel { pub order_id: Uuid, pub needs_venue_cancel: bool }
pub(crate) async fn cancel_siblings_in(tx: &mut sqlx::PgConnection, filled: &OrderAggregateState)
        -> Result<Vec<SiblingCancel>, sqlx::Error>
pub(crate) async fn release_children_in(tx: &mut sqlx::PgConnection, entry: &OrderAggregateState)
        -> Result<Vec<Uuid>, sqlx::Error>             // sets release_on_fill = false; ids to route after commit
pub async fn after_commit(state: &AppState, cancels: Vec<SiblingCancel>, released: Vec<Uuid>)
```
Rules.
- Bracket: the entry order is the parent. The two exit legs have the opposite side, `parent_order_id` = entry, `contingency = 'bracket'`, `release_on_fill = true`, status `armed`
  (take-profit is a limit; stop-loss is a stop or stop-limit). The exit legs are siblings: a fill on one cancels the other.
- When the entry is `filled` (or `canceled` with `cum_qty > 0`), `release_children_in` sizes both legs to `cum_qty` and releases them.
  A limit leg routes. A stop leg routes if `placement` is `Native`, else it stays `armed` and the watcher takes it (the watcher skips `release_on_fill = true`).
  Entry canceled with `cum_qty = 0`: the children are canceled.
- OCO: the second order has `parent_order_id` = the first. Canceling either leg cancels both.
- A leg with a parent and `contingency IS NULL` is a roll leg and keeps the "cancel the roll, not a leg" refusal.
  A bracket exit leg can be canceled alone; its sibling stays.
- Kill: the `parent_order_id IS NULL` filters in `risk_kill` must also match `contingency IS NOT NULL`, or OCO seconds survive a kill.

- [ ] Failing DB tests (`src/contingency.rs`, `src/execution.rs`):
  `fill_cancels_armed_sibling_in_the_fill_tx` (one transaction: the fill and the sibling cancel are visible together),
  `a_rolled_back_fill_leaves_the_sibling_armed` (force the fill to fail after the sibling cancel; the sibling is still `armed`),
  `fill_marks_routed_sibling_for_venue_cancel` (`needs_venue_cancel = true`; the adapter gets one cancel after commit),
  `second_fill_after_sibling_cancel_is_booked_and_alerted` (both fills booked once each, position is the sum, an `oco_double_fill` alert row),
  `bracket_children_are_held_until_the_entry_fills` (the adapter saw 1 submit, the entry),
  `entry_fill_releases_children_sized_to_cum_qty`, `entry_canceled_flat_cancels_children`,
  `bracket_cancel_of_the_entry_cancels_children`, `oco_cancel_of_one_leg_cancels_both`,
  `roll_leg_still_cannot_be_canceled_alone`, `kill_cancels_oco_and_bracket_legs`.
- [ ] Run: `cargo test --bin oms contingency -- --ignored --skip real_docker` (with `OMS_TEST_DATABASE_URL`) -> FAIL (module missing).
- [ ] Implement. `apply_once` calls `cancel_siblings_in` and `release_children_in` inside its transaction, after the fill event is appended and before commit. `after_commit` runs after commit (venue cancel, route released orders).
  Detect a fill with `is_fill_event`. Validate in `submit_contingent`: exit sides opposite the entry, take-profit on the profit side of the entry, stop-loss on the loss side, OCO legs in the same portfolio and instrument.
  Risk: the entry is checked at placement. Each released leg is checked again at release (it reduces, so it passes in `REDUCING`).
- [ ] Run -> PASS, plus the `risk_kill`, `execution`, `order_entry` and `stop_watch` ignored suites.
- [ ] Commit: `feat(orders): bracket and OCO linked by the OMS`.

### Task 8: Native bracket and OCO at the venue

**Files:**
- Modify: `crates/gateway/src/adapter.rs` (`BrokerAdapter::submit_group`), `crates/gateway/src/runtime.rs` (`Contingency`), `connectors/mod.rs` (`Manifest.native_contingencies`)
- Modify: `connectors/alpaca/adapter.rs`, `connectors/binance/adapter.rs`, `connectors/ibkr_tws/adapter.rs` and `client.rs`
- Modify: `src/order_entry.rs` (`submit_contingent` picks native or linked), `crates/gateway/src/connectors/testdata/venues.json`
- Create: `alpaca/testdata/order_bracket.json`, `binance/testdata/oco_order_list.json`

**Interfaces:**
```rust
// gateway/src/runtime.rs
pub enum Contingency { Bracket, Oco }
// connectors/mod.rs: ALPACA [Bracket, Oco], BINANCE [Oco], IBKR_TWS [Bracket, Oco], the rest []
pub struct Manifest { /* ... */ pub native_contingencies: &'static [Contingency] }
// adapter.rs
pub struct BrokerGroup { pub kind: Contingency, pub orders: Vec<BrokerOrderRequest> }  // orders[0] is the entry (bracket) or the first leg (oco)
async fn submit_group(&self, group: &BrokerGroup) -> Result<Vec<BrokerOrderResponse>, BrokerError>   // default: refuse, like refuse_legs
```
Alpaca: one `POST /v2/orders` with `order_class=bracket|oco`, `take_profit`, `stop_loss`; leg venue ids come from the response.
Binance: `POST /api/v3/orderList/oco` (limit maker plus stop-loss-limit). IBKR TWS: `parentId`, `transmit` only on the last order, `ocaGroup` with cancel-with-block.
Binance has no spot bracket, so a Binance bracket stays OMS-linked. The venue holds a native group, so its legs are `routed` rows with an `external_order_id`, not `armed`,
and `cancel_siblings_in` skips legs the venue holds.

- [ ] Failing gateway tests with saved responses: `alpaca::adapter::tests::bracket_body_has_take_profit_and_stop_loss`,
  `binance::adapter::tests::oco_params_pair_limit_maker_and_stop_loss_limit`,
  `ibkr_tws::adapter::tests::bracket_children_carry_parent_id_and_last_transmits`, `default_submit_group_is_refused`.
- [ ] Failing DB tests: `native_oco_leg_fill_does_not_double_cancel` (the venue's cancel event for the sibling applies once),
  `venue_that_rejects_a_group_rejects_every_leg` (all rows `rejected`, none left `armed`),
  `a_venue_without_native_oco_falls_back_to_linked`.
- [ ] Run: `cargo test -p gateway group` -> FAIL.
- [ ] Implement the three adapters and the native-or-linked choice. Update `venues.json`.
- [ ] Run `cargo test -p gateway`, `cargo test --bin oms boundary_tests` and the ignored suite -> PASS.
- [ ] Commit: `feat(gateway): native bracket and OCO where the venue has them`.
- [ ] **Release point 3.** Full suites green. Note on the Linear issue: live paper checks of native groups are still owed.

---

## Step 4: web and docs

### Task 9: Order ticket Advanced section

**Files:**
- Modify: `clients/web/src/components/trading/OrderTicket.tsx` (state L160-L205, submit L236), `types.ts`, `TradeBlotter.tsx` (L259), `clients/web/src/api/submitOrder.ts`
- Create: `clients/web/src/components/trading/AdvancedOrder.tsx`, `AdvancedOrder.test.tsx`
- Modify: the venue API client (add `native_order_types`, `native_contingencies`)

**Interfaces:**
```ts
// types.ts
export type OrderType = "market" | "limit" | "stop" | "stop_limit" | "trailing_stop";
export type Placement = "native" | "synthetic" | "refused";
export interface AdvancedState {
  stopPrice: string; trailMode: "amount" | "percent"; trailValue: string;
  takeProfit: string; stopLoss: string; oco: boolean;
}
// AdvancedOrder.tsx (shadcn Collapsible, Select, Input, Switch, Badge; closed by default)
export function placementFor(venue: VenueInfo, orderType: OrderType): Placement
export function AdvancedOrder(props: { venue: VenueInfo; orderType: OrderType; value: AdvancedState;
                                       onChange: (v: AdvancedState) => void; onOrderType: (t: OrderType) => void }): JSX.Element
```
`submitOrder` sends `stop_price`, `trail_amount`, `trail_percent` and `contingency` (same shape as `models.rs`).
The ticket shows a `Badge` "native" or "synthetic" next to the order type, from the chosen account's venue. "refused" disables Send and says why.
The blotter shows "synthetic" for synthetic rows, and the cancel reason of a stop that did not trade.
Use shadcn/ui parts and the app theme only.

- [ ] Failing tests (vitest, like the other component tests): `is closed by default`, `shows native for a venue that lists stop`,
  `shows synthetic for stop on a venue without it`, `refuses stop_limit where nothing can take it and disables send`,
  `take profit and stop loss together send a bracket body`, `oco switch needs a second leg`, `trailing sends exactly one of amount or percent`.
- [ ] Run: `cd clients/web && npm test -- AdvancedOrder` -> FAIL (component missing).
- [ ] Implement `AdvancedOrder`, wire it into `OrderTicket` and `submitOrder`, add the blotter badge.
- [ ] Run: `npm test`, `npm run build`, `npm run lint` -> PASS. Then `cargo build` (embeds `dist`).
- [ ] Browser check on a throwaway local OMS: open the ticket, switch accounts, watch the badge change. If no browser run is possible, say so in the commit body.
- [ ] Commit: `feat(web): advanced order ticket with stops, trailing and brackets`.

### Task 10: Docs page and architecture

**Files:**
- Create: `docs-site/src/content/docs/trade/stop-orders.md`
- Modify: `docs-site/astro.config.mjs` (sidebar), `docs-site/src/content/docs/trade/order-entry.md` (link), `docs-site/src/content/docs/trade/risk-and-kill.md` (kill cancels stops), `docs-site/src/content/docs/changelog.md`
- Modify: `docs/contributing/architecture.md` (Order flow: `stop_watch.rs`, `stops.rs`, `contingency.rs`; "Where things live" row)

Page content, plain words: native versus synthetic and how to tell; which venue holds which type (from the manifests);
a synthetic stop sends a market order and can fill away from the stop price; no fire on a stale price; GTC only; survives a restart;
risk checked twice and what a refused trigger looks like; trailing by amount and by percent; bracket and OCO, native versus linked, the double-fill case; kill cancels them.

- [ ] Failing check: add the sidebar entry first. `cd docs-site && npm run build` -> FAIL (page missing).
- [ ] Write the page and the other edits. Run `cd docs-site && npm run build` -> PASS.
- [ ] Run `graft build`.
- [ ] Commit: `docs: stop orders and contingencies`.
- [ ] Ask the user before cutting a release. Docs publish on push to main and users install the latest release, so a user-facing doc change needs one.
