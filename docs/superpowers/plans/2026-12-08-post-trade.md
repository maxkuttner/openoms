# Post-Trade Reporting Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Transaction cost analysis (slippage against the arrival price and the market VWAP, per order and per strategy), a daily statement per portfolio, CSV exports for accounting, and a FIX drop copy of every execution, with web pages and docs.

**Architecture:** Every order stores an arrival price at acceptance. A sweep stores one `order_tca` row per finished order (arrival and interval VWAP from stored bars). A statement is computed on demand from the same ordered input list that rebuilds positions, cut at a time (`positions::as_of`), and valued with stored `daily_close` rows only. All CSV goes through one shared module extracted from the allocation report. The drop copy is a new kind of session on the existing FIX acceptor: a queue table filled by a trigger, sent in order, deleted after the send.

**Tech Stack:** Rust (axum, sqlx/Postgres, tokio, utoipa, QuickFIX through the `gateway` crate), React + TS with shadcn/ui, Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-08-post-trade-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- Never use the `.env` database. `#[ignore]` DB tests run only with `OMS_TEST_DATABASE_URL` set to a throwaway Postgres (`docker run -d --rm -p 5433:5432 --shm-size=1g -e POSTGRES_PASSWORD=pw postgres:16`), always with `-- --ignored --skip real_docker` (real_docker deletes `oms-postgres`/`oms-pgdata`). Every test pool comes from `strategies::test_support::dev_pool`.
- Reports read; they never write to a book. No new code calls `persist_fill`, `persist_fee` or `persist_transfer`.
- A statement never reads live marks. A line with no stored close shows NULL values and a reason, never 0.
- Amounts stay in the instrument currency. No FX, no sum across currencies. Quantity and money sums in a CSV total use integer 1e-8 units (`allocations::split::to_units`/`from_units`), not float sums.
- Every CSV cell goes through `csv::text` or `csv::num`. The allocation report CSV stays byte for byte the same.
- A drop copy session never sends to the order path: any application message from it gets a BusinessReject.
- Oms-schema tables are unprefixed, in `db/migrations/ods/oms/`. Next free numbers: `0096` and `0097` (last is `0095`). The test in `src/setup/database/assets.rs` (`migrations(&TARGETS[1]).len()`) goes from `96` to `97` in Task 2 and to `98` in Task 7. `public` needs none.
- No new config keys. The drop copy uses `[fix_acceptor]`.
- Code comments: short, plain, ASD-STE100 style. UI: shadcn/ui and the app theme only (tables are shadcn `Table`, no chart library needed here).
- Single user, prerelease: no compat shims. Public repo: no references to the user's servers.
- Commit per task, conventional commits. After the last task run `graft build`.

## Review Focus

1. A reported number that is wrong without saying so (a missing close read as 0, a stale mark used as arrival, a VWAP from too few bars, slippage with the wrong sign for a sell, currencies mixed in one average). -> Task 3 `slippage_sign_for_buy_and_sell`, `vwap_needs_80_percent_coverage`, `vwap_skips_null_volume_and_uses_built_bars_only`; Task 4 `summary_never_mixes_currencies`; Task 5 `a_missing_close_gives_null_not_zero`.
2. The statement disagreeing with the position engine (a second fold, a cut at the wrong time, a late fill, base fees, allocation transfers). -> Task 5 `closing_equals_opening_plus_the_days_inputs`, `statement_matches_positions_when_nothing_follows`, `a_late_fill_changes_the_regenerated_day`, `allocation_transfers_appear_as_trades`.
3. A reader who sees more than their grant allows (another portfolio in a summary, an order of a portfolio without `PositionsView`, a CSV that skips the check the JSON has). -> Task 4 `tca_summary_lists_only_viewable_portfolios`; Task 5 `statement_needs_positions_view`; Task 6 `csv_needs_the_same_grant_as_json`, `every_download_writes_an_audit_row`.
4. CSV that is unsafe or unstable (formula cell, comma or quote in an instrument name, the allocation report changing, float noise in totals). -> Task 1 `allocation_csv_is_unchanged`, `csv_guards_formula_cells`; Task 6 `trades_csv_totals_in_integer_units`, `range_over_the_cap_is_refused`.
5. TCA state drift (a row recomputed after a fix, two sweeps, a restart, an order measured twice, an algo child measured on its own). -> Task 4 `two_sweeps_store_one_row`, `an_algo_child_is_not_measured`, `the_row_survives_bar_pruning`.
6. A drop copy that loses, repeats out of order, or leaks (events of another portfolio, an order path from the downstream, a restart mid-queue, a disabled session still queueing). -> Task 7 `trigger_queues_only_matching_portfolios`, `a_disabled_session_queues_nothing`; Task 8 `a_downstream_order_is_a_business_reject`, `queue_rows_are_sent_in_order_and_deleted_after_the_send`, `an_offline_downstream_gets_the_backlog_at_logon`, `replay_range_requeues_once`.

---

### Task 1: Shared CSV module

**Files:**
- Create: `src/csv.rs`
- Modify: `src/main.rs` (`mod csv;`), `src/allocations/report.rs` (use the shared helpers), `src/allocations/api.rs` (use `csv::response`)

**Interfaces:**
- Produces (`csv`):
  - `pub fn num(x: f64) -> String`: the code of `allocations::report::num` (at most 8 decimals, no float noise, `0` for zero, empty for a non-finite number).
  - `pub fn text(s: &str) -> String`: the code of `allocations::report::text` (a leading `= + - @ tab CR` gets a `'`, then quote if the cell has `, " LF CR`).
  - `pub fn line(cells: &[String]) -> String`: cells joined with `,` and ended with `\n`.
  - `pub fn units_total(values: impl IntoIterator<Item = f64>) -> f64`: the sum in integer 1e-8 units (`to_units`, `from_units`).
  - `pub fn response(filename: &str, body: String) -> axum::response::Response`: `200`, `Content-Type: text/csv; charset=utf-8`, `Content-Disposition: attachment; filename="..."`. The name keeps only `[A-Za-z0-9._-]`; any other character becomes `_`.
- `allocations::report::to_csv` calls these and its output does not change.

- [ ] **Step 1: Write the failing tests** in `src/csv.rs` `mod tests` (move the cell tests of the allocation report here, keep the report tests there):
  - `csv_guards_formula_cells` (`=SUM(A1)`, `+1`, `-1`, `@x`, tab and CR starts)
  - `csv_quotes_commas_quotes_and_line_breaks`
  - `num_has_no_float_noise_and_blanks_non_finite` (`0.1 + 0.2` gives `0.3`; `NaN` and infinity give an empty cell; `-0.0` gives `0`)
  - `units_total_adds_in_integer_units` (a thousand adds of `0.1` give exactly `100`)
  - `response_has_csv_headers_and_a_safe_filename` (`a"b/c.csv` becomes `a_b_c.csv`)
  - In `src/allocations/report.rs`: `allocation_csv_is_unchanged` (the existing expected strings of `csv_has_header_leg_rows_and_total` and `csv_lists_unsplit_fees_before_the_total`, compared byte for byte with a literal copied before the change).

- [ ] **Step 2: Run, expect a compile failure** (module missing)
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms csv:: allocations::report` -> FAIL.

- [ ] **Step 3: Implement.** Move `num` and `text` out of `report.rs` (delete them there). Keep `push_rows` and `to_csv` in the report. Add `line`, `units_total`, `response`. The existing authz route test `report_shows_only_viewable_children_as_json_and_csv` must pass without change.

- [ ] **Step 4: Run, expect pass**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms csv:: allocations::report authz_route_tests::report_shows` -> PASS (the DB tests need `OMS_TEST_DATABASE_URL` and `-- --ignored --skip real_docker`).

- [ ] **Step 5: Commit** `refactor(csv): share the csv helpers of the allocation report`

---

### Task 2: Migration 0096 and the arrival price on every order

**Files:**
- Create: `db/migrations/ods/oms/0096_ORDER_ARRIVAL_TCA.sql`, `src/tca/mod.rs`, `src/tca/arrival.rs`
- Modify: `src/main.rs` (`mod tca;`), `src/setup/database/assets.rs` (count `96` -> `97`), `src/order_entry.rs` (`submit_inner`, `trigger_stop`), `src/approvals.rs` (`approve`), `src/algos/place.rs` (make `fresh_price` `pub(crate)` stays; no change of rule)

**Interfaces:**
- Migration produces:
  - `ALTER TABLE order_state ADD COLUMN arrival_px NUMERIC CHECK (arrival_px IS NULL OR arrival_px > 0), ADD COLUMN arrival_at TIMESTAMPTZ`
  - `order_tca(order_id UUID PRIMARY KEY REFERENCES order_state(order_id), portfolio_id UUID NOT NULL REFERENCES portfolio(id), instrument_id TEXT NOT NULL, side TEXT NOT NULL, filled_qty NUMERIC NOT NULL, avg_px NUMERIC NOT NULL, notional NUMERIC NOT NULL, currency TEXT NOT NULL, arrival_px NUMERIC, arrival_at TIMESTAMPTZ, vwap_px NUMERIC, vwap_from TIMESTAMPTZ NOT NULL, vwap_to TIMESTAMPTZ NOT NULL, vwap_bars INTEGER NOT NULL DEFAULT 0, slippage_arrival_bps DOUBLE PRECISION, slippage_vwap_bps DOUBLE PRECISION, arrival_reason TEXT, vwap_reason TEXT, computed_at TIMESTAMPTZ NOT NULL DEFAULT now())`, with indexes on `(portfolio_id, vwap_to)` and `(vwap_to)`
- Produces (`tca::arrival`):
  - `pub fn price_for(mark: Option<Mark>, now: DateTime<Utc>) -> Option<(f64, DateTime<Utc>)>`: calls `algos::place::fresh_price`. One place for the rule.
  - `pub async fn stamp(conn: &mut PgConnection, order_id: Uuid, at: Option<(f64, DateTime<Utc>)>) -> Result<(), sqlx::Error>`: sets `arrival_px` and `arrival_at`, only for a row where both are NULL or `reset = true`; with `None` it does nothing. A second function `restamp` overwrites (approval, stop trigger).
- Behaviour: `submit_inner` stamps every new order in its transaction after the gates pass, except an algo child (it has `contingency = 'algo'`) and an algo parent (its price is in `algo_order`). An order held for approval is not stamped until `approve` restamps it. `trigger_stop` restamps at the trigger. A stale mark leaves NULL and never refuses the order.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`):
  - `a_plain_order_gets_the_fresh_mid_as_arrival` (mark 99/101 two seconds old: `arrival_px = 100`, `arrival_at` equals the mark time)
  - `a_last_only_mark_is_the_arrival_price`
  - `a_stale_mark_leaves_arrival_null_and_the_order_is_accepted` (mark 5 minutes old)
  - `an_algo_child_is_not_stamped` and `an_algo_parent_keeps_its_algo_row_price` (`order_state.arrival_px` stays NULL; `algo_order.arrival_px` is as before)
  - `approval_stamps_the_arrival_price` (a held order has NULL until approved)
  - `a_triggered_stop_gets_a_new_arrival_price` (the price at the trigger, not at placement)
  - `order_tca_columns_exist` (insert one row, read it back)
  - The `assets.rs` count test expects `97`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms tca::arrival setup::database::assets -- --ignored --skip real_docker` -> FAIL (no columns, count is 96).

- [ ] **Step 3: Implement** the migration, `tca::arrival`, and the three call sites. Use the mark store the call site already holds (`state.marks().get_any(instrument_id)`), and `Utc::now()` as the clock.

- [ ] **Step 4: Run, expect pass** (same command, plus `cargo test --bin oms order_entry approvals algos` for the existing tests) -> PASS.

- [ ] **Step 5: Commit** `feat(tca): store an arrival price on every order (migration 0096)`

---

### Task 3: TCA maths (pure) and the VWAP query

**Files:**
- Create: `src/tca/measure.rs`, `src/tca/vwap.rs`
- Modify: `src/tca/mod.rs`

**Interfaces:**
- Produces (`tca::measure`, no I/O):
  - `pub const VWAP_MIN_COVERAGE_PCT: i64 = 80;`
  - `pub struct Measure { pub slippage_arrival_bps: Option<f64>, pub slippage_vwap_bps: Option<f64>, pub arrival_reason: Option<String>, pub vwap_reason: Option<String> }`
  - `pub fn measure(side: OrderSide, avg_px: f64, arrival_px: Option<f64>, vwap: Result<f64, String>) -> Measure`: uses `algos::schedule::slippage_bps` for both numbers. No arrival gives the reason `"no fresh price at acceptance"`. An `Err(reason)` VWAP gives that reason.
  - `pub struct Row { pub group: String, pub currency: String, pub orders: i64, pub measured_arrival: i64, pub measured_vwap: i64, pub arrival_bps: Option<f64>, pub vwap_bps: Option<f64> }`
  - `pub fn aggregate(rows: &[(String, String, f64, Option<f64>, Option<f64>)]) -> Vec<Row>`: input per order is `(group, currency, notional, slippage_arrival_bps, slippage_vwap_bps)`. Output is sorted by group then currency. A mean is `sum(bps * notional) / sum(notional)` over the orders that have that number. No order with a number gives `None`, not 0.
- Produces (`tca::vwap`):
  - `pub struct Vwap { pub px: f64, pub bars: i64, pub minutes: i64 }`
  - `pub fn compute(bars: &[(f64, f64, f64, f64)], minutes: i64) -> Result<Vwap, String>`: input per bar is `(high, low, close, volume)`. Typical price `(h + l + c) / 3` weighted by volume. Fewer than `VWAP_MIN_COVERAGE_PCT` percent of `minutes` with a volume gives `Err("not enough volume data")`. Zero total volume gives the same error.
  - `pub fn window(from: DateTime<Utc>, to: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>, i64)`: the first whole minute at or after `from`, the minute of `to` (end excluded), and the minute count. If that gives zero minutes (an order inside one minute) it widens to the minute that holds `from`, with count 1.
  - `pub async fn market(pool: &PgPool, instrument_id: i64, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Result<Vwap, String>, sqlx::Error>`: reads `market_bar` rows with `tier = '1m'`, `origin = 'built'`, `volume IS NOT NULL`, `open_time >= start AND open_time < end`, then `compute`.

- [ ] **Step 1: Write the failing tests** in `measure.rs` and `vwap.rs`:
  - `slippage_sign_for_buy_and_sell` (buy at 101 against 100 is +100 bps; sell at 99 against 100 is +100; sell at 101 is -100)
  - `no_arrival_price_gives_a_reason_not_a_number`
  - `a_bad_vwap_gives_its_reason_and_keeps_the_arrival_number`
  - `aggregate_weights_by_notional` (two orders: 10 bps on 100 000 and 40 bps on 300 000 give 32.5)
  - `aggregate_skips_orders_without_a_number_but_counts_them` (`orders = 3`, `measured_arrival = 2`)
  - `aggregate_all_unmeasured_is_none_not_zero`
  - `aggregate_keeps_currencies_apart` (same group, USD and EUR: two rows)
  - `vwap_is_volume_weighted_typical_price` (two bars with known numbers)
  - `vwap_needs_80_percent_coverage` (10 minutes, 7 bars: Err; 8 bars: Ok)
  - `window_widens_to_the_minute_of_a_short_order`
  - `window_ignores_the_partial_first_and_last_minute`
  - DB (`#[ignore]`): `vwap_skips_null_volume_and_uses_built_bars_only` (a `venue` bar and a NULL-volume bar in range do not count) and `vwap_of_an_unknown_listing_is_not_enough_data`

- [ ] **Step 2: Run, expect a compile failure**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms tca::measure tca::vwap` -> FAIL.

- [ ] **Step 3: Implement.** Pure functions first. Plain loops, no float comparison to a total. The query uses the primary key `(instrument_id, tier, open_time)`.

- [ ] **Step 4: Run, expect pass** (same command, then the two DB tests with `-- --ignored --skip real_docker`) -> PASS.

- [ ] **Step 5: Commit** `feat(tca): slippage, interval VWAP and weighted aggregation`

---

### Task 4: TCA store, sweep and API

**Files:**
- Create: `src/tca/store.rs`, `src/tca/sweep.rs`, `src/tca/api.rs`
- Modify: `src/tca/mod.rs`, `src/main.rs` (spawn `tca::sweep::supervise`, routes `GET /orders/{id}/tca`, `GET /tca`, OpenAPI paths and schemas), `src/authz_route_tests.rs`

**Interfaces:**
- Produces (`tca::store`):
  - `pub struct OrderTca` (the `order_tca` row, `Serialize` + `ToSchema`, plus `order_id`, `portfolio_code`, `symbol`, `strategy_code: Option<String>`)
  - `pub async fn compute_one(pool: &PgPool, order_id: Uuid, now: DateTime<Utc>) -> Result<bool, sqlx::Error>`: builds and inserts one row `ON CONFLICT (order_id) DO NOTHING`. Returns whether it inserted. The inputs: order side, `cum_qty`, `avg_px`, arrival (`COALESCE(order_state.arrival_px, algo_order.arrival_px)` and its time), window start (arrival time, or `created_at` if none; for an algo parent `GREATEST(that, algo_order.start_at)`), window end (`last_trade_at`; for an algo parent the latest `last_trade_at` of its children), `contract_size` and currency of the instrument (same join as `positions::load`).
  - `pub async fn due(pool: &PgPool, now: DateTime<Utc>, limit: i64) -> Result<Vec<Uuid>, sqlx::Error>`: orders with `cum_qty > 0`, a terminal status (`filled`, `canceled`, `expired`, or an algo parent in state `done`), no `order_tca` row, window end at least `BAR_DELAY` (3 minutes) old, not an algo child (`contingency = 'algo'`), and either an own fill event or an algo parent (a roll parent has neither). Oldest first.
- Produces (`tca::sweep`): `pub async fn run_once(pool: &PgPool, now: DateTime<Utc>) -> Result<usize, sqlx::Error>` and `pub fn supervise(state: AppState)` (every 60 s, restart-safe, same pattern as `allocations::finalize::supervise`).
- Produces (`tca::api`):
  - `GET /orders/{id}/tca` -> `OrderTca`, or `{ "status": "pending" }` for a finished or working order without a row. 403 as for any order the caller cannot view (`require_order_grant(View)`).
  - `GET /tca?from=&to=&portfolio_id=&group=strategy|portfolio|order&format=json|csv`: `from` and `to` are UTC dates on the window end (default last 30 days, at most 366). `group=order` lists rows. The others return `tca::measure::Row` per group and currency. Only portfolios with `PositionsView` for the caller are read (`authz::visible_portfolios`). An unknown `group` or `format` is 400. The CSV uses `csv::response`, one header line, no total row.

- [ ] **Step 1: Write the failing tests** (`#[ignore]`, `dev_pool`):
  - `a_filled_order_gets_one_row_with_both_slippages` (arrival 100, fills at 101, bars around 100.5)
  - `an_order_without_arrival_is_stored_with_a_reason`
  - `an_order_without_bars_is_stored_with_a_vwap_reason`
  - `an_order_whose_last_fill_is_under_three_minutes_old_is_not_due`
  - `a_canceled_order_with_a_partial_fill_is_measured_and_one_with_none_is_not`
  - `an_algo_parent_is_measured_from_algo_start_and_its_children_are_not` (`an_algo_child_is_not_measured`)
  - `a_roll_parent_is_not_measured`
  - `two_sweeps_store_one_row` and `the_row_is_never_updated` (change `avg_px` on the order afterwards; the row stays)
  - `the_row_survives_bar_pruning` (delete the bars after the sweep; the API still returns the numbers)
  - `summary_never_mixes_currencies`
  - `tca_summary_lists_only_viewable_portfolios`, `group_strategy_uses_the_strategy_of_the_portfolio_and_none_otherwise`
  - `order_tca_needs_view_access_on_the_order`
  - `tca_csv_has_a_header_and_guards_cells` (an instrument symbol `=1+1`)
  - `bad_group_or_range_is_400`

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms tca:: -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Keep SQL in `store.rs`, the rules in `measure.rs`. One row insert per order, in its own statement: a failed order does not stop the batch (log it and go on).

- [ ] **Step 4: Run, expect pass** (same command) -> PASS. Then `cargo test --bin oms authz_route_tests::tca -- --ignored --skip real_docker`.

- [ ] **Step 5: Commit** `feat(tca): per-order and per-strategy slippage store, sweep and API`

---

### Task 5: Statement core and JSON API

**Files:**
- Create: `src/statements/mod.rs`, `src/statements/build.rs`, `src/statements/api.rs`
- Modify: `src/positions.rs` (`as_of`, make `Replayed` readable), `src/main.rs` (`mod statements;`, route `GET /portfolios/{id}/statement`, OpenAPI), `src/authz_route_tests.rs`

**Interfaces:**
- Produces (`positions`):
  - `pub struct Held { pub net_qty: f64, pub avg_cost: f64, pub realized_pnl: f64 }`
  - `pub async fn as_of(conn: &mut PgConnection, portfolio_id: Uuid, cutoff: DateTime<Utc>) -> Result<HashMap<String, Held>, sqlx::Error>`: runs `replay_sql()` for the portfolio, keeps the rows with `trade_at < cutoff` (the list is ordered by `trade_at` first, so this is a prefix), folds them with the existing `replay`. No second position engine.
- Produces (`statements::build`):
  - `pub struct Statement { pub portfolio_id, pub portfolio_code, pub date: NaiveDate, pub from: DateTime<Utc>, pub to: DateTime<Utc>, pub generated_at: DateTime<Utc>, pub summary: Vec<CurrencySummary>, pub positions: Vec<Line>, pub trades: Vec<Trade>, pub fees: Vec<Fee> }` (`Serialize`, `ToSchema`)
  - `pub struct Line { pub instrument_id, pub symbol, pub currency, pub open_qty, pub open_avg_cost, pub close_qty, pub close_avg_cost, pub realized_pnl_day: f64, pub open_close_px: Option<f64>, pub open_close_date: Option<NaiveDate>, pub close_px: Option<f64>, pub close_date: Option<NaiveDate>, pub close_kind: Option<String>, pub unrealized_open: Option<f64>, pub unrealized_close: Option<f64>, pub total_pnl: Option<f64>, pub no_price_reason: Option<String> }`
  - `pub struct Trade { pub at, pub order_id: Option<Uuid>, pub instrument_id, pub symbol, pub side, pub qty, pub price, pub execution_id: Option<String>, pub venue: Option<String>, pub source: String /* fill | allocation_in | allocation_out | reported */, pub currency }`
  - `pub struct Fee { pub at, pub order_id, pub instrument_id, pub symbol, pub amount, pub currency, pub effect: String, pub fee_id }`
  - `pub struct CurrencySummary { pub currency, pub realized_pnl_day: f64, pub total_pnl: Option<f64>, pub unpriced_lines: i64, pub fees: Vec<(String, f64)> }`
  - `pub fn total_pnl(open: &Held, close: &Held, class, contract_size, open_px: Option<f64>, close_px: Option<f64>) -> Option<f64>`: pure. `(realized_close + unrealized_close) - (realized_open + unrealized_open)`. A flat end needs no close (its unrealized is 0). A held end without a close gives `None`. Uses `positions::value`.
  - `pub fn day_bounds(date: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>)`
  - `pub async fn build(pool: &PgPool, portfolio_id: Uuid, date: NaiveDate, now: DateTime<Utc>) -> Result<Option<Statement>, sqlx::Error>`: `None` for an unknown portfolio. Closes: the latest `daily_close` row with `session_date <= date` and at least `date - 7 days`, for the close end; the same rule with `date - 1` for the open end. Trades: fill events (price and quantity from the payload, time = `COALESCE(occurred_at, created_at)`), allocation rows (`allocation_in` and `allocation_out`, at `created_at`), and `reported_fill` rows, all in `[from, to)`. Fees: `order_fee` rows whose fill time (the replay's rule), else `booked_at`, is in the day. Lines: every instrument with a nonzero open or close quantity, or any trade or realized change that day.
- `GET /portfolios/{id}/statement?date=YYYY-MM-DD` -> `Statement`. 400 for a bad date. 422 `"the day is not finished"` for today or later (UTC). 403 without `PositionsView` on the portfolio (same status as an unknown portfolio).

- [ ] **Step 1: Write the failing tests:**
  - Pure: `total_pnl_is_realized_plus_unrealized_change` (long 10 at cost 100, close 100 to 103, one sell of 4 at 105 that day: checked by hand), `a_flat_end_needs_no_close`, `a_held_end_without_a_close_gives_none`, `a_short_is_signed_correct`, `day_bounds_are_utc_midnights`.
  - DB (`#[ignore]`, `dev_pool`):
    - `closing_equals_opening_plus_the_days_inputs` (open qty + signed fills + allocation transfers + base fees = close qty, per instrument)
    - `statement_matches_positions_when_nothing_follows` (close qty, avg cost and realized equal the `position` table row for a day that is the last with any input)
    - `a_late_fill_changes_the_regenerated_day` (a fill with an older `occurred_at` booked after: the old day changes, and the response differs from the first one)
    - `allocation_transfers_appear_as_trades` (both portfolios, `allocation_out` and `allocation_in` at the allocation time)
    - `a_reported_fill_appears_as_a_reported_trade`
    - `fees_sit_on_the_day_of_their_fill_and_keep_their_currency` (a quote fee, a base fee, an `other` fee in a third currency)
    - `a_missing_close_gives_null_not_zero` and `a_close_older_than_7_days_is_not_used`
    - `the_close_date_and_kind_are_shown`
    - `a_day_with_no_activity_has_only_the_held_lines` and `an_unknown_portfolio_is_none`
    - Route tests: `statement_needs_positions_view` (403 with no grant and for another portfolio), `today_and_a_bad_date_are_refused` (422, 400).

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms statements:: -- --ignored --skip real_docker` (pure tests need no flags) -> FAIL.

- [ ] **Step 3: Implement.** Make `replay` return its map to `as_of` only (`pub(crate)` for `Replayed` fields, no behaviour change). Money fields stay `f64` as in `Position`. Do not add a stored table.

- [ ] **Step 4: Run, expect pass** (same command) -> PASS. Then `cargo test --bin oms positions::` to check the rebuild tests are unchanged.

- [ ] **Step 5: Commit** `feat(statements): daily portfolio statement from the position input list`

---

### Task 6: CSV exports and the audit trail

**Files:**
- Create: `src/statements/export.rs`
- Modify: `src/statements/api.rs`, `src/main.rs` (routes `GET /portfolios/{id}/exports/trades`, `GET /portfolios/{id}/exports/fees`; OpenAPI), `src/authz_route_tests.rs`

**Interfaces:**
- Produces (`statements::export`):
  - `pub fn statement_csv(s: &Statement, section: Section) -> String`; `Section` is `Summary | Positions | Trades | Fees` (`parse` for `summary`, `positions`, `trades`, `fees`).
  - `pub fn trades_csv(rows: &[Trade]) -> String` and `pub fn fees_csv(rows: &[Fee]) -> String`. Columns:
    - trades: `time_utc,portfolio,order_id,instrument,symbol,side,quantity,price,currency,execution_id,venue,source`, then one `TOTAL` row per currency and side-signed quantity is not summed (only the count of rows and the notional `qty * price` sum per currency, in integer units).
    - fees: `time_utc,portfolio,order_id,instrument,symbol,fee_id,amount,currency,effect`, then one `TOTAL` row per currency (integer units).
    - positions: `instrument,symbol,currency,open_qty,open_avg_cost,close_qty,close_avg_cost,realized_pnl_day,close_px,close_date,close_kind,unrealized_close,total_pnl,note` (the note is the `no_price_reason`). Time is ISO 8601 UTC with `Z`.
    - summary: `currency,realized_pnl_day,total_pnl,unpriced_lines,fee_currency,fee` (the layout of the allocation report: one row per fee currency).
  - `pub async fn range(pool, portfolio_id, from: NaiveDate, to: NaiveDate) -> Result<Range, RangeError>`: UTC dates, `to` included, at most 366 days. At most 50 000 rows (`RangeError::TooMany`). Same trade and fee queries as `build`, over a range. `build` and `range` share the query functions, so a day in a range equals the statement for that day.
- Routes:
  - `GET /portfolios/{id}/statement?date=&format=csv&section=` -> CSV with `Content-Disposition: attachment; filename="statement-<code>-<date>-<section>.csv"`. A missing `section` with `format=csv` is 400.
  - `GET /portfolios/{id}/exports/trades?from=&to=&format=json|csv` and `.../fees`. Default JSON. 422 `"narrow the range"` over the cap. 400 for a bad date, a range over 366 days or `from > to`.
- Every CSV response writes `audit_event(actor, action = 'export.download', target_principal_id = NULL, detail = {portfolio_id, kind, from, to, rows})` in the same request, before the body is returned. A failed audit write fails the download (500). JSON reads are not audited.

- [ ] **Step 1: Write the failing tests:**
  - Pure: `trades_csv_totals_in_integer_units` (a thousand fills of 0.1 give a total of exactly 100 and no float tail), `csv_cells_are_guarded` (a symbol `=cmd|' /C calc'!A0`, a name with a comma and a quote), `empty_ranges_still_have_a_header`, `summary_csv_has_a_row_per_fee_currency`, `positions_csv_leaves_the_price_blank_not_zero_when_there_is_no_close`.
  - DB (`#[ignore]`): `a_range_equals_the_sum_of_its_days` (three statements against one range export), `range_over_the_cap_is_refused` (50 001 rows through a test cap constant) and `a_range_over_366_days_is_400`, `every_download_writes_an_audit_row` and `a_json_read_writes_none`, `csv_needs_the_same_grant_as_json` (403 for both without `PositionsView`), `a_section_is_required_for_csv`, `the_filename_is_safe` (a portfolio code with a quote).

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms statements::export -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement** on top of `csv`. The TCA CSV of Task 4 moves to `csv::response` if it did not use it yet (no output change).

- [ ] **Step 4: Run, expect pass** (same command) -> PASS.

- [ ] **Step 5: Commit** `feat(statements): csv exports for statements, trades, fees with an audit row`

---

### Task 7: Drop copy sessions: migration 0097, queue trigger, admin API, codec fields

**Files:**
- Create: `db/migrations/ods/oms/0097_DROP_COPY.sql`, `src/dropcopy/mod.rs`, `src/dropcopy/store.rs`, `src/dropcopy/api.rs`
- Modify: `src/main.rs` (`mod dropcopy;`, admin routes, OpenAPI), `src/setup/database/assets.rs` (count `97` -> `98`), `crates/gateway/src/fix_acceptor/mod.rs` (`ClientReport::Exec` gets `account: Option<String>` and `transact_time: Option<DateTime<Utc>>`), `crates/gateway/src/fix_acceptor/codec.rs` (tags 1 and 60), `src/strategies/session.rs` (pass `None` for both)

**Interfaces:**
- Migration produces:
  - `drop_copy(code TEXT PRIMARY KEY, sender_comp_id TEXT NOT NULL, target_comp_id TEXT NOT NULL, password_hash TEXT NOT NULL, allowed_addresses TEXT[] NOT NULL DEFAULT '{}', portfolio_ids UUID[], enabled BOOLEAN NOT NULL DEFAULT true, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (sender_comp_id, target_comp_id), CHECK (portfolio_ids IS NULL OR cardinality(portfolio_ids) > 0))`
  - `drop_copy_queue(drop_copy_code TEXT NOT NULL REFERENCES drop_copy(code) ON DELETE CASCADE, global_position BIGINT NOT NULL, queued_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (drop_copy_code, global_position))`
  - Function `order_event_enqueue_drop_copy()` and an `AFTER INSERT` trigger on `order_event`: for events of type `order_routed`, `order_partially_filled`, `order_filled`, `order_canceled`, `order_rejected`, `order_expired`, insert one row per `enabled` drop copy where `portfolio_ids IS NULL OR the order's portfolio = ANY(portfolio_ids)`. The order's portfolio comes from `order_state` (the same join as migration 0037). An algo parent has no execution event of its own, so it queues nothing.
- Produces (`dropcopy::store`):
  - `pub struct DropCopy { code, sender_comp_id, target_comp_id, allowed_addresses, portfolio_ids: Option<Vec<Uuid>>, enabled }` and `pub fn session_key(&DropCopy) -> SessionKey`
  - `list`, `get_by_comp_ids`, `create(code, sender, target, password, addresses, portfolio_ids)`, `update(code, enabled, addresses, portfolio_ids)`, `delete(code)`
  - `pub async fn backlog(pool) -> Result<HashMap<String, (i64, Option<DateTime<Utc>>)>, sqlx::Error>`: queued count and the oldest `queued_at`
  - `pub async fn clear_queue(conn, code)`; `create` checks that the comp-id pair is not a strategy's pair (409).
- Produces (`dropcopy::api`, admin routes, MFA like strategy create):
  - `GET /drop-copy` (admin): sessions with `connected: bool` (false until Task 8), `queued`, `oldest_queued_at`
  - `POST /drop-copy` `{ code, sender_comp_id, target_comp_id, allowed_addresses?, portfolio_ids? }` -> 201 with the generated password, shown once (32 random characters), stored with `strategies::hash_fix_password`
  - `PATCH /drop-copy/{code}` `{ enabled?, allowed_addresses?, portfolio_ids? }`; `enabled = false` clears the queue
  - `DELETE /drop-copy/{code}`
  - Each write restarts the acceptor (`FixSessions::restart`) once Task 8 wires it. In this task the call is a TODO-free no-op behind `state.fix_sessions().restart(...)`, which already exists for strategies, and the response reports `sessions_logged_out`.
- Codec: with `account` set, tag 1 is written. With `transact_time` set, tag 60 is written as `YYYYMMDD-HH:MM:SS.mmm` UTC. With both `None`, the message is byte for byte as before.

- [ ] **Step 1: Write the failing tests:**
  - Gateway (no DB): `an_exec_with_account_and_time_carries_tags_1_and_60`, `an_exec_without_them_encodes_as_before`.
  - DB (`#[ignore]`, `dev_pool`): `trigger_queues_only_matching_portfolios` (two portfolios, one session on the first), `an_all_portfolios_session_queues_every_order`, `a_disabled_session_queues_nothing`, `disabling_clears_the_queue`, `only_execution_events_are_queued` (a `order_submitted` and a `order_fee_charged` queue nothing), `deleting_a_session_deletes_its_queue`, `a_comp_id_pair_of_a_strategy_is_refused`, `a_duplicate_pair_is_refused`, `the_password_is_stored_as_a_hash_and_shown_once`.
  - Route tests: `drop_copy_admin_routes_need_admin_and_mfa`, `an_empty_portfolio_list_is_400`, `an_unknown_portfolio_id_is_400`.
  - The `assets.rs` count test expects `98`.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test -p gateway fix_acceptor::codec` -> FAIL; and `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms dropcopy:: setup::database::assets -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement** the migration, store, API and the codec fields. The queue is the truth. Nothing here sends a message.

- [ ] **Step 4: Run, expect pass** (both commands) -> PASS. Then `cargo test -p gateway` and `cargo test --bin oms strategies::session` (strategy reports are unchanged).

- [ ] **Step 5: Commit** `feat(dropcopy): session table, queue trigger and admin API (migration 0097)`

---

### Task 8: Drop copy runtime on the FIX acceptor

**Files:**
- Create: `src/dropcopy/send.rs`
- Modify: `src/dropcopy/mod.rs`, `src/dropcopy/api.rs` (`connected`, `POST /drop-copy/{code}/replay`), `src/strategies/session.rs` (`FixSessions::start` session list, `StrategyLogon::check`, `run`), `src/app_state.rs` (if the sender needs a handle), `src/main.rs` (spawn the report loop)

**Interfaces:**
- `FixSessions::start` builds the session list from `state.strategies().all()` and `dropcopy::store::list` (enabled rows). The logon check looks up the key in the strategies first, then in the drop copies. A drop copy logon runs the same checks as a strategy one that apply: known pair, password (bcrypt), address list, one live session per code, `enabled`.
- `run` (inbound): `LoggedOn` for a drop copy key marks it live and starts `dropcopy::send::replay`. `LoggedOut` marks it not live. `Request(_)` on a drop copy key sends `ClientReport::BusinessReject { ref_msg_type, text: "drop copy accepts no orders" }` and goes no further. Strategy paths are unchanged.
- Produces (`dropcopy::send`):
  - `pub async fn report_for(pool: &PgPool, order_id: Uuid, global_position: i64, event_type: &str) -> Result<Option<ClientReport>, sqlx::Error>`: for any order origin. `ClOrdID` = `fix_cl_ord_id`, else `client_order_id`. `Symbol` = the broker symbol (as `status_report`), else the instrument id. `Account` = the account code. `TransactTime` = `COALESCE(occurred_at, created_at)` of the event. A Trade report takes `ExecID`, `LastQty`, `LastPx`, `CumQty`, `LeavesQty`, `AvgPx` from the event payload (`execution_id` else the global position). Other events take quantities from the order as it stands and `text` from the reason. Uses `strategies::session::{exec_for, ord_status}`.
  - `pub async fn replay(state: &AppState, code: &str)`: under one lock per code, reads the queue oldest first, builds each report, sends it with `FixSessions::send`, and deletes the row only after `send` returned true. A row that builds to `None` is deleted. The loop stops at the first failed send. It stops when the session is no longer live.
  - `pub async fn report_loop(state: AppState)`: on each `OrderLaneEvent::Appended` of an execution event, runs `replay` for every live drop copy with queued rows. On `RecvError::Lagged` it runs `replay` for every live one, as `strategies::session::report_loop` does.
- `POST /drop-copy/{code}/replay` `{ from, to }` (admin, MFA): puts every execution event of the session's portfolios with a trade time in `[from, to)` back in the queue (`INSERT ... ON CONFLICT DO NOTHING`), at most 100 000 rows (422 over), and runs `replay`. Returns the number queued.
- `GET /drop-copy` `connected` is true while a session is logged on.

- [ ] **Step 1: Write the failing tests.** A QuickFIX test initiator in the style of `fix_acceptor::tests::client`, helper in `src/dropcopy/test_support.rs` (`#[cfg(test)]`):
  - Pure: `a_trade_report_uses_the_payload_values` (a partial fill, then a fill: `CumQty`, `AvgPx` and `LastQty` are those of each event, not the final order), `a_non_fix_order_is_reported_with_its_client_order_id`, `a_report_has_account_and_transact_time`.
  - DB + live acceptor (`#[ignore]`):
    - `an_offline_downstream_gets_the_backlog_at_logon` (three fills while no session; logon; three reports in order; queue empty)
    - `queue_rows_are_sent_in_order_and_deleted_after_the_send` (the send fails once: row kept; next logon sends it)
    - `a_downstream_order_is_a_business_reject` (a `NewOrderSingle` from the drop copy: 35=j, no order stored)
    - `a_wrong_password_and_a_wrong_address_are_refused`
    - `a_session_sees_only_its_portfolios`
    - `a_strategy_session_still_works_beside_a_drop_copy` (both live, a strategy order gets its report and the drop copy gets its copy)
    - `a_restart_after_a_create_keeps_the_queue`
    - `replay_range_requeues_once` (two calls queue each event once; the downstream de-duplicates on `ExecID`)
    - `a_live_fill_reaches_a_logged_on_downstream_without_a_poll`
    - `a_lagged_lane_replays_for_live_sessions`
  - Skip rule: tests that open a socket use `free_port()` as the acceptor tests do.

- [ ] **Step 2: Run, expect fail**
  `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) OMS_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5433/postgres cargo test --bin oms dropcopy:: -- --ignored --skip real_docker` -> FAIL.

- [ ] **Step 3: Implement.** Do not change `strategies::session::replay`. Share nothing but `exec_for`, `ord_status`, `fill_of`. If two QuickFIX sessions of one acceptor need a shared helper, put it in `fix_acceptor`, not in the strategy code.

- [ ] **Step 4: Run, expect pass** (same command, then `cargo test --bin oms strategies:: fix` and `cargo test -p gateway fix_acceptor`) -> PASS.

- [ ] **Step 5: Commit** `feat(dropcopy): send every execution over the FIX acceptor`

---

### Task 9: Web: TCA and Statements pages

**Files:**
- Create: `clients/web/src/tca.ts`, `clients/web/src/statements.ts`, `clients/web/src/pages/trading/Tca.tsx`, `clients/web/src/pages/trading/Statements.tsx`, tests `clients/web/src/tca.test.ts`, `clients/web/src/statements.test.ts`, `clients/web/src/pages/trading/Statements.test.tsx`
- Modify: `clients/web/src/App.tsx` (routes `tca` and `statements`), the sidebar next to `allocations`, `clients/web/src/api/types.ts`, `clients/web/src/components/trading/TradeBlotter.tsx` (an "Execution quality" block in the order detail, next to `AlgoDetail`)

**Interfaces:**
- `tca.ts`: `bpsLabel(bps)` (the style of `slippageLabel` in `algos.ts`: a sign, one decimal, ` bps`, an empty cell for null), `tcaPath(params)`, `csvPath(params)`, `reasonText(row)` (why a number is missing), `groupRows(rows)`.
- `statements.ts`: `statementPath(portfolioId, date)`, `csvPath(portfolioId, date, section)`, `rangeCsvPath(portfolioId, kind, from, to)`, `lastFinishedDay(now)` (the UTC day before today), `isFinished(date, now)`, `lineNote(line)` (the reason a line has no value), `fmtMoney(n, currency)`. Reuse `fmtNum` of `allocations.ts` if it fits.
- `Tca.tsx`: shadcn `Table`, a date range and a group switch (Strategy, Portfolio, Order). A summary row shows `measured / orders` next to each number, and the reason for a missing one as muted text. A CSV button (same blob download as `Allocations.tsx`, errors shown with `toast`).
- `Statements.tsx`: a portfolio select (portfolios with positions access), a date input (max = last finished UTC day), shadcn `Tabs` for Summary, Positions, Trades, Fees, a CSV button per tab, a range export (from, to) for trades and fees. A line with no close shows an em dash and its reason, never 0. The page says "UTC day".
- Execution quality block: arrival price and time, VWAP and its bar count, the two numbers, or the reason.
- shadcn/ui only. No chart.

- [ ] **Step 1: Write the failing tests:** `bpsLabel` cases (`+12.3 bps`, `-0.4 bps`, `0.0 bps` with no sign, null and NaN empty), `lastFinishedDay` at a UTC midnight edge, `isFinished` for today and tomorrow, `lineNote` text, `csvPath` encoding, and a render test of `Statements` with a mocked API (a line without a close shows the reason and no `0.00`; the CSV button calls the CSV path of the open tab; a future date disables the load button).

- [ ] **Step 2: Run, expect fail**
  `cd clients/web && npm test -- tca statements` -> FAIL.

- [ ] **Step 3: Implement** with shadcn/ui components and the app theme. No new UI library.

- [ ] **Step 4: Run, expect pass**
  `cd clients/web && npm test && npm run build` -> PASS. Then `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo build` (the binary embeds `dist`) -> PASS.

- [ ] **Step 5: Commit** `feat(web): TCA and statements pages with csv downloads`

---

### Task 10: Docs

**Files:**
- Create: `docs-site/src/content/docs/trade/reports.md`, `docs-site/src/content/docs/integrations/drop-copy.md`
- Modify: `docs-site/astro.config.mjs` (add `"trade/reports"` after `"trade/algos"`, and `"integrations/drop-copy"` after `"integrations/interactive-brokers"`), `docs/contributing/architecture.md` (rows in "Where things live": TCA -> `src/tca/`, Statements and exports -> `src/statements/`, `src/csv.rs`, Drop copy -> `src/dropcopy/`; one sentence under Order flow for the arrival price), `docs-site/src/content/docs/trade/api.md` (the new routes and the arrival fields), `docs-site/src/content/docs/configuration/reference.md` (one line: the drop copy uses `[fix_acceptor]`), the release notes file the repo uses

**Interfaces:** none. The pages cover:
- `reports.md`: what TCA measures and the two benchmarks, the sign rule with a worked buy and sell example, when an order has no number and why (stale mark at acceptance, no volume), how VWAP is built (typical price, `built` bars, 80 % rule, one-minute coarse case), that a row is stored once and does not change; the statement (UTC day, finished days only, what the opening and closing lines are, realized and total P&L with a worked example, why a line can have no value, that it is computed on demand and a late fill changes a past day, no cash and no FX); the CSV files and their columns; who can see what and that downloads are logged.
- `drop-copy.md`: what the downstream receives (which events, which tags), how to create a session and what the password is, TLS and the shared port, that creating a session restarts the acceptor, ExecID de-duplication, at-least-once, sequence numbers that restart at Logon, the backlog and the replay call, a disabled session, what is not sent, and a short QuickFIX client settings example for the downstream.

- [ ] **Step 1: Write the failing check.** Add the sidebar entries first, with no pages yet.

- [ ] **Step 2: Run** `cd docs-site && npm run build` -> FAIL, and the error names `trade/reports`.

- [ ] **Step 3: Write** the pages and the other edits. Plain language, short sentences, the style of `allocations.md`.

- [ ] **Step 4: Run, expect pass**
  `cd docs-site && npm run build` -> PASS (no broken links). Then `graft build` and `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms` -> PASS.

- [ ] **Step 5: Commit** `docs(post-trade): reports and drop copy pages, architecture notes`
