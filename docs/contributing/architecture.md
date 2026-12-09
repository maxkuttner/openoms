# Architecture

The OMS is one Rust binary (`src/`) and three library crates (`crates/`).
The binary owns the database, the HTTP API and the order flow.
The `gateway` crate owns everything that talks to a broker or exchange.

## Crates

- `crates/gateway`: connectors, the FIX engine glue, and the market data gateway (`md/`).
  It has no database and no Kafka. `boundary_tests::gateway_depends_on_no_database_or_kafka` enforces this.
- `crates/dataprovider`: the shared quote types and the `LiveQuoteFeed` and `FeedSymbology` traits.
- `crates/risk`: pure pre-trade risk rules (`evaluate`). No I/O, no clock, no storage.

## Order flow

An order passes through four steps. Each step has one owner.

1. **Order entry** (`src/order_entry.rs`): the one order path.
   REST, the FIX acceptor and Flatten all submit and cancel here.
   Every order gets the same checks, including `risk_engine.rs`.
2. **Order engine** (`src/order_engine.rs`): the one writer of order state.
   It applies each venue event in turn. Connectors report events to it. They never write to the database.
3. **Execution** (`src/execution.rs`, `src/reconciler.rs`): a reconciler per connection moves venue events into the engine.
   It also pulls the fills that the stream missed. One transaction books each fill and its events.
4. **Positions** (`src/positions.rs`): the read model of net quantity, cost basis and realized P&L.
   Unrealized P&L is not stored. It needs a mark.

Stops and contingent orders add three files beside this flow:

- `src/order_entry.rs` (`placement`) decides if an order is native, synthetic or refused.
- `src/stops.rs` holds the pure trigger and trailing rules. `src/stop_watch.rs` reads the `armed` rows on each price update and calls `trigger_stop`, which checks risk again.
- `src/contingency.rs` links bracket and OCO orders: it releases exits after the entry fills and cancels the partner.

Compliance runs inside the same gate (`risk_gate` in `src/order_entry.rs`), after the risk checks.
`crates/risk/src/compliance.rs` is pure. `src/compliance.rs` loads the facts. An order above the approval
threshold is held as `pending_approval` (only at placement). `src/approvals.rs` approves, rejects and expires it,
and it is the only place that moves a held order on, apart from cancel and kill.

Every order that passes the gates gets an arrival price (`src/tca/arrival.rs`, same transaction as the order state). Approval and a stop trigger take it again. TCA reads it later.

Block orders add `src/allocations/`. A block is a normal order with a plan. When it is terminal, `finalize` splits its fills once at the average price and `apply` moves the position (`positions::persist_transfer`). Placement checks each child in `risk_gate` (`gate.rs`).

Execution algos add `src/algos/`. An algo parent is a local order (status `armed`, not synthetic, never routed) with a row in `algo_order`; each slice is a row in `algo_slice` (the claim: one child per parent and sequence number). A child is a normal order with `contingency = 'algo'` and `parent_order_id`, gated in `risk_gate` at `Phase::Trigger`. `run.rs` is the supervised scheduler (one pass about every 5 seconds, or on a poke), `schedule.rs` is the pure maths, `volume.rs` reads the stored bars, `child.rs` places a slice, `cancel.rs` cancels children, `view.rs` builds the `algo` block. Child fills reach the parent through `progress_algo_parent` in ingest. Lock order is parent, child, position. Children are left out of working exposure while the parent is open; the parent counts with `leaves_qty`.

The order state machine lives in `src/domain/orders/`.

## Market data

- **Feeds** (`crates/gateway/src/md/`, `src/feeds.rs`): each feed turns a venue's wire protocol into normalized quotes.
  `src/feeds.rs` finds a feed by its code.
- **Marks** (`src/marks.rs`, `src/mark_router.rs`): `mark_router` is the only writer of marks.
  When several sources can price an instrument, the best-ranked source that still sends quotes wins.
- **Venue sources** (`src/venue_sources.rs`): the `venue_source` table sets which product serves a venue, in what order.
  Admins change the order on the Data feeds board.
  The product list comes from `crates/gateway/src/md/products.rs`.
- **Market stream** (`src/market_stream.rs`): `GET /market/stream` sends a listing's live candle, order book and trades to the web app.

## Options and futures

- `src/derivative_markets.rs`: which markets list options or futures, and which instruments each covers.
- `src/contracts.rs`: the contract store. Each listed contract is one instrument per market.
- `src/derivatives_api.rs`: the API behind the Options and Futures tabs.
- A connector lists contracts with a `ContractSource` (`crates/gateway/src/md/contracts.rs`).
  A broker trades a contract that another connector listed through `ContractRouting` (`crates/gateway/src/routing.rs`).
- `src/futures/` holds the futures roots, front-month logic and the sync job.

## Auth and users

- `src/local_auth.rs`, `src/oidc.rs`, `src/sessions.rs`: passwords, authenticator codes, single sign-on and sessions.
- `src/auth.rs`, `src/auth_api.rs`, `src/accounts.rs`: the request middleware, the `/auth/*` routes and account creation.
- `src/authz.rs`, `src/access_grants.rs`, `src/users_api.rs`: roles and portfolio access. A role is data in the `role_permission` table.

## Setup and database

- `oms init`, `oms database migrate` and the other subcommands live in `src/setup/`.
- `db/migrations/ods/` holds the SQL migrations in two schemas.
  `public` holds reference data: venues, currencies, instruments and calendars.
  `oms` holds the OMS's own tables: orders, principals, connections and settings.
- `db/scripts/` holds seed SQL. `db/access/` holds role and grant definitions.

## Web app

`clients/web` is a Vite, React and TypeScript app, built with shadcn/ui.
`npm run build` writes `clients/web/dist`. `src/cockpit.rs` embeds that folder in the binary and serves it at `/app/`.
Trading screens are for every user. The Admin Panel is for admins.

## Background jobs

Each recurring loop is a job in the registry (`src/jobs/registry.rs`). The Jobs
page and `/admin/jobs/scheduled` read it. To add a loop:

1. Add a `JOB` const (`JobSpec`: name, description, schedule) to the loop file.
2. Call `registry::register` when the loop starts.
3. Wrap each pass in `registry::run`. Return `Idle` when nothing changed. Idle
   passes are counted, not stored.
4. If the loop has a supervisor that restarts it, call `registry::panicked` there. Six loops have one: `approval_expiry`, `risk_watch`, `stop_watch`, `tca_sweep`, `algo_scheduler` and `allocation_finalize`. A panic in any other loop stops it, and the job shows as stale.

Do not wrap a stream (order engine, market data, FIX session, outbox). A stream
has no passes. Keep the hot path free of the registry: it only records after a
pass and never blocks or fails the loop. Stored runs go through `run_store.rs`.

## Where things live

| To change | Look in |
|---|---|
| A broker or exchange | `crates/gateway/src/connectors/<name>/` |
| The connector list | `crates/gateway/src/connectors/mod.rs` (`all()`) |
| What data a product serves | `crates/gateway/src/md/products.rs` |
| Pre-trade risk rules | `crates/risk/src/` |
| Portfolio risk and kill switch | `crates/risk/src/`, `src/risk_watch.rs`, `src/risk_kill.rs`, `src/risk_api.rs`, `src/limits_api.rs` |
| Order checks and booking | `src/order_entry.rs`, `src/order_engine.rs` |
| Order state machine | `src/domain/orders/` |
| Stop orders, trailing and the stop watcher | `src/stops.rs` (trigger rules), `src/stop_watch.rs` (the watcher), `src/order_entry.rs` (`placement`, `trigger_stop`) |
| Compliance (restricted list, portfolio rules, approval threshold) | `crates/risk/src/compliance.rs` (pure decision), `src/compliance.rs` (facts), `src/compliance_api.rs` (admin routes) |
| Held orders: approve, reject, timeout | `src/approvals.rs` |
| Block orders and allocations | `src/allocations/` (`split.rs` rounding, `gate.rs` placement checks, `finalize.rs` sweep, `apply.rs` booking, `report.rs`, `api.rs`) |
| Execution algos (TWAP, VWAP, POV) | `src/algos/` (`schedule.rs`, `volume.rs`, `place.rs`, `child.rs`, `run.rs`, `cancel.rs`, `view.rs`, `store.rs`) |
| Execution quality (TCA) | `src/tca/` (`arrival.rs`, `vwap.rs`, `measure.rs`, `store.rs`, `sweep.rs`, `api.rs`) |
| Statements and CSV exports | `src/statements/` (`build.rs`, `export.rs`, `api.rs`), `src/csv.rs` |
| FIX drop copy | `src/dropcopy/` (`store.rs`, `api.rs`, `send.rs`), `crates/gateway/src/fix_acceptor/` |
| Bracket and OCO | `src/contingency.rs` |
| Kafka events page | `src/kafka_events.rs`, `src/kafka_reader.rs`, `src/kafka_events_api.rs`, `src/kafka_outbox.rs` |
| Background job registry | `src/jobs/registry.rs`, `src/jobs/run_store.rs` |
| Prices and marks | `src/marks.rs`, `src/mark_router.rs` |
| Options and futures | `src/contracts.rs`, `src/derivatives_api.rs`, `src/futures/` |
| Sign-in and permissions | `src/auth.rs`, `src/authz.rs`, `src/local_auth.rs` |
| Database schema | `db/migrations/ods/` |
| CLI setup commands | `src/setup/` |
| Web app | `clients/web/src/` |
| User documentation | `docs-site/src/content/docs/` |

## Kafka events reader

The Kafka tab of the Events page shows the messages the OMS published.

- `src/kafka_events.rs`: the pure logic. Filters, merge, cuts and the response types.
- `src/kafka_reader.rs`: the I/O. `RdKafkaSource` implements the `KafkaSource` trait.
  It only assigns partitions. It uses a throwaway group id and never commits.
- `src/kafka_outbox.rs`: `OutboxStatus`, the backlog and the last send or error.
- `src/kafka_events_api.rs`: the admin routes. Two reads run at once at most.

To add a topic, add it to `KafkaConfig`, to `KafkaKind` and to the topic list in the web app.

The broker tests are `#[ignore]` and their names start with `real_kafka`.
Start a broker, then run:

```sh
OMS_TEST_KAFKA_BROKER=localhost:9092 cargo test --bin oms real_kafka -- --ignored
```
