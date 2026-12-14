# Adding a connector

A connector is one broker or venue that the OMS can trade through.
Its code lives in the gateway crate (`crates/gateway`), one directory per connector.
This guide follows Bybit (`crates/gateway/src/connectors/bybit/`), a crypto venue with REST orders,
a private execution stream and a public quote feed.

Other connectors to copy:
`okx/` and `binance/` (crypto, like Bybit), `alpaca/` (REST orders, options), `ibkr_tws/` (options and futures), `ibkr/` (FIX only).

## Rules

- The gateway has no database and no Kafka.
  A connector reports what the venue did to the order engine and never books anything.
- Central code never names a connector. It reads everything from `connectors::all()`.
- A connector is one directory. Keep all its code there.
- The price side runs under the market data gateway (`crates/gateway/src/md/`).
  The connector supplies a feed. `gateway::md` decides what to subscribe and runs the session.
- A price-only vendor (Databento OPRA) lives in `crates/gateway/src/md/`, not under `connectors/`.

## Steps

1. **Create the directory.**
   Add `crates/gateway/src/connectors/<name>/` with these files:
   - `mod.rs`: the manifest and the `Connector` implementation.
   - `adapter.rs`: REST orders, the credential type and the instrument universe.
   - `stream.rs`: the execution stream.
   - `feed.rs`: the public quote feed.

2. **Write the manifest.**
   A `static MANIFEST: Manifest` describes the connector (see `Manifest` in `connectors/mod.rs`).
   Bybit sets `code: "BYBIT"` and `credential_kind: "Bybit"`.
   `redaction` lists the fields that the UI never shows.
   `instrument_classes` lists what order entry accepts (`&["SPOT"]`).
   `native_order_types` lists the order types the venue holds itself: `MARKET_LIMIT`, `MARKET_LIMIT_STOPS`, or your own list.
   `native_contingencies` lists the bracket or OCO groups the venue holds itself (`NO_GROUPS` if none). A connector that lists one overrides `BrokerAdapter::submit_group`.
   `order_flags` lists the order flags the venue takes (`ReduceOnly`, `PostOnly`; `NO_FLAGS` if none). A connector without them calls `adapter::refuse_flags` in `submit_order`. A margin venue also overrides `BrokerAdapter::margin` and `order_capacity`: the ticket shows them and order entry checks the order against `order_capacity`.
   List a stop type only if the adapter sends it to the venue and parses it back from open orders and the stream.
   An order type that is not listed is refused at order entry.
   A limit that depends on the instrument or the time in force (Alpaca: no plain stop on crypto, stops take day or gtc only) is refused in the adapter's `submit_order`.
   `exec_stream: true` means the connector runs a stream next to its adapter.
   Set `live_only` if the broker has no paper environment.
   `quotes: QuoteScope::OwnVenue` means the connector prices its own venue only.
   `venue` points to a function that returns the `Venue`: name, description, `docs_url`, environments and credential fields.
   `docs_url` must point to your docs page (step 11).

3. **Write the credential type and the adapter** (`adapter.rs`).
   `BybitCredentials` holds the stored fields. `typed(creds, MANIFEST.credential_kind)` reads it and refuses another kind.
   `BybitAdapter` implements `BrokerAdapter` (`submit_order`, `cancel_order`, `open_orders`, `order_status`).
   It also implements `InstrumentProvider` (`list_instruments`) for the universe, and `ExecutionSource` for pulls.
   Return `BrokerError` for failures. A 5xx or 429 is not a rejection.

4. **Write the execution stream** (`stream.rs`).
   `stream::run(env, adapter, health, tx)` connects to the venue's private WebSocket.
   `gateway::stream_supervisor::supervise` restarts it with back-off.
   The stream sends `VenueEvent`s into `tx`.
   It does not book fills. The reconciler books each fill once, and pulls what the stream missed
   through `ExecutionSource` (`fills_since`, `open_order_snapshot`, `scopes`, `hints`).

5. **Write the quote feed** (`feed.rs`).
   `BybitFeed` implements three traits from `crates/dataprovider`:
   `DataProvider` (its `code()`), `FeedSymbology` (map venue symbols to the catalog) and `LiveQuoteFeed` (`run_session`).
   Quotes go out as normalized `Quote`s. Their `source_code` must equal the product code (step 8).

6. **Write the `Connector` implementation** (`mod.rs`).
   Required: `manifest`, `connect` and `verify`.
   - `connect` builds the adapter and returns `Connected { adapter, source, venue_stream }`.
   - `verify` checks a key before save, with a cheap call that has no side effects (`checked(...)`).
   Optional, all default to none:
   - `universe_provider`: loads the instrument universe (set `universe: true`).
   - `public_feed`: returns `PublicFeed { symbology, label, source }`. Bybit uses the label `"BYBIT/SPOT"`.
   - `public_closes`: a `CloseSource` for daily closes. Bybit has `BybitCloses`.
     A connector with a public feed must also have public closes under its own code.
   - `public_bars`: a `BarSource` for bar history. Binance has `BinanceBars`. Bybit has none.
   - `contract_sources`: option chains and futures expiries (see below).
   - `connection_feed`, `data_plans` and `detect_plan`: market data over a broker session, and its paid plans (Alpaca, IBKR).

7. **Register the connector** in `crates/gateway/src/connectors/mod.rs`.
   Add `pub mod <name>;`, then add `&<name>::<Type>` to `all()`.
   The order in `all()` is the order the web app lists venues.

8. **Add the product** in `crates/gateway/src/md/products.rs`.
   A feed that marks instruments needs a `Product` in `products()`.
   Bybit uses `own("BYBIT", "Bybit", "Bybit", bybit)`.
   The product code must equal `Quote.source_code`.
   Set `bars`, `trades`, `depth` and `contracts` to what the feed serves.
   The `venue_source` rows for the venue come from this list.
   Admins change the order on the Data feeds board (`PUT /admin/venue-sources/{venue}`).

9. **Add the migration.**
   Migrations live in `db/migrations/ods/`. Use the next free number in each folder.
   - `public/NNNN_INSERT_<NAME>_VENUE.sql`: the venue row (see `0026_INSERT_OKX_VENUE.sql`).
     Instruments load with this venue, so it must exist first.
     No feed migration: the `venue_source` rows come from the product list (step 8).
   - For a new database, also add the venue to `db/scripts/seed_crypto_venues.sql` and its calendar to `db/scripts/seed_calendars.sql`.

10. **Add the tests.** Use fakes and saved responses. Never call the network.
    - Keep real venue responses in `<name>/testdata/*.json` and read them with `include_str!`.
      Bybit has `order_history.json`, `ws_order_filled.json`, `kline_1d.json` and others.
    - Test each parser: orders, executions, instruments, closes and URLs.
    - Update the golden file `crates/gateway/src/connectors/testdata/venues.json` (the `GET /admin/venues` output).
    - Update the lists that pin today's connectors:
      `connectors::tests::every_public_feed_keeps_its_label` and `feeds::tests::public_feeds_are_the_four_crypto_venues` (in `src/feeds.rs`).
    - Run `cargo test -p gateway` and `cargo test --bin oms`.

11. **Write the docs page** at `docs-site/src/content/docs/integrations/<name>.md`.
    Say what each credential field means and where to get it. Do not put this in the UI.
    Add the page to the sidebar in `docs-site/astro.config.mjs`.

## Options and futures

A connector that lists contracts implements `ContractSource` (`crates/gateway/src/md/contracts.rs`).
- `product()` and `kinds()` name the owner and the kinds it lists.
- `lists(market_venue, kind)` says whether it can list that kind on that market. Return false for the rest.
- `list(...)` returns the `ListedContract`s for an underlying.

Return it from `Connector::contract_sources` or from `BrokerAdapter::contract_source` (Alpaca, IBKR TWS).
List the kinds in the product's `contracts` field.

A broker that trades contracts another connector listed implements `ContractRouting` (`crates/gateway/src/routing.rs`).
`trades(...)` says what it can trade. `route(...)` finds the broker's own id and symbol.
Return it from `BrokerAdapter::contract_routing`.

## Optional

To import a credential from environment variables (`oms config import-env`), add a block to `src/setup/import_env.rs`.

## Boundary tests

These tests in `src/boundary_tests.rs` keep the structure true:
- `central_files_name_no_connector` fails if a central file names a connector.
- `a_connector_is_one_directory` fails if connector code is left in the OMS.
- `only_the_market_data_gateway_sends_quotes` fails if code outside a feed holds a quote sender.
- `order_adapter_carries_no_prices` fails if the order adapter serves prices.

## Checklist

- [ ] `connectors/<name>/` with manifest, adapter and stream (and feed, if public)
- [ ] `pub mod` and an entry in `all()`
- [ ] A `Product` in `md/products.rs`, if the feed marks instruments
- [ ] Venue migration and the seed scripts
- [ ] Tests with saved responses, and the pinned lists updated
- [ ] A docs page, in the sidebar, matching `docs_url`
- [ ] `cargo test -p gateway` and `cargo test --bin oms` pass
