---
title: Changelog
description: What changed in each OpenOMS release.
---

Generated from the commit history by `cz bump` on every release.

## v0.58.3 (2027-01-02)

### Fix

- **risk**: own kill halts owned strategies; closed portfolios refuse orders (ERO-65..70)

## v0.58.2 (2027-01-01)

## v0.58.1 (2027-01-01)

### Fix

- **docs**: regenerate openapi.json for the AGPL-3.0-only license field

## v0.58.0 (2027-01-01)

### Feat

- license OpenOMS under AGPL-3.0 with a contributor licence agreement (ERO-63)

## v0.57.0 (2026-12-30)

### Feat

- Trade entry analytics panel replaces the orders and positions tabs (ERO-54)

## v0.56.0 (2026-12-30)

### Feat

- price US stocks from Alpaca SIP and Databento EQUS.MINI (ERO-60)

## v0.55.2 (2026-12-27)

### Fix

- **docs**: keep the landing background moving on phones (ERO-58)

## v0.55.1 (2026-12-25)

### Fix

- spell the product name OpenOMS everywhere a person reads it (ERO-57)

## v0.55.0 (2026-12-24)

### Feat

- Positions in the book's base currency, with a Total row (ERO-55)

## v0.54.0 (2026-12-24)

### Feat

- **docs**: animated landing intro and a gruvbox-style light theme

## v0.53.0 (2026-12-23)

### Feat

- Positions page with a book picker (ERO-55)

## v0.52.0 (2026-12-23)

### Feat

- flat logo and a neutral dark theme

## v0.51.0 (2026-12-22)

### Feat

- one list pattern across the cockpit (ERO-53, ERO-51)

## v0.50.1 (2026-12-18)

### Fix

- regular-weight numbers and cells in tables (ERO-52)

## v0.50.0 (2026-12-17)

### Feat

- IBM Plex type and a readable size scale (ERO-52)

### Fix

- drop the status line under each broker stream (ERO-50)

## v0.49.2 (2026-12-17)

### Fix

- drop the key icon and User ID badge from API Keys (ERO-48)

## v0.49.1 (2026-12-17)

### Fix

- API Keys page fills the full width (ERO-48)

## v0.49.0 (2026-12-16)

### Feat

- API Keys page laid out as a keys table (ERO-49)

## v0.48.0 (2026-12-16)

### Feat

- sort, filter and page the instruments table (ERO-47)

### Fix

- drop grey help paragraphs from the web UI (ERO-48)

## v0.47.1 (2026-12-16)

### Fix

- option smile works with the market closed (ERO-45)

## v0.47.0 (2026-12-14)

### Feat

- option IV sweep, term structure and volatility surface (ERO-45)

## v0.46.0 (2026-12-14)

### Feat

- the 3D mark is the only logo, with a light variant (ERO-46)

## v0.45.0 (2026-12-14)

### Feat

- option greeks, IV smile and strategy what-if (ERO-45)

## v0.44.0 (2026-12-14)

### Feat

- margin view, pre-trade margin check, reduce-only and post-only (ERO-42)

## v0.43.0 (2026-12-14)

### Feat

- Hyperliquid perpetuals and funding booking (ERO-42)

## v0.42.0 (2026-12-14)

### Feat

- **docs-site**: hero clip shows the main user features (ERO-44)

## v0.41.0 (2026-12-13)

### Feat

- **docs-site**: product clip in the landing page hero

## v0.40.4 (2026-12-09)

## v0.40.3 (2026-12-09)

### Fix

- **web**: strategies page explains itself

## v0.40.2 (2026-12-09)

### Fix

- **web**: drop two hint lines from the options tab

## v0.40.1 (2026-12-09)

## v0.40.0 (2026-12-09)

### Feat

- **web**: honest price source label; docs for IBKR option prices
- **web**: options chain status line and ATM fallback
- **market**: carry IBKR line refusals in the chain quote frames
- **web**: five quick expiries and a date picker
- **web**: options chain data status

### Fix

- **web**: closed market wins over stale prices
- **web**: label only live sides as live
- **market**: clear refusals without a mark, cap the message
- **web**: expiry picker review fixes
- **web**: chain status review fixes

## v0.39.0 (2026-12-09)

### Feat

- **web**: live kafka messages on the events page
- **kafka**: admin endpoints for kafka messages and endpoint health
- **kafka**: read-only rdkafka source and outbox status
- **kafka**: pure window, decode, filter and merge for the events reader

### Fix

- **web**: kafka tab review fixes
- **kafka**: bound concurrent reads, scrub outbox error
- **kafka**: keep collected messages on poll error, tidy
- **kafka**: cap pending payloads, test windows

## v0.38.0 (2026-12-09)

### Feat

- **web**: group the sidebar into portfolios, orders and post-trade

## v0.37.0 (2026-12-09)

### Feat

- **jobs**: record the slow and daily loops, and panics, in the registry
- **jobs**: record the fast background loops in the registry
- **web**: jobs page shows the real scheduled and one-off jobs
- **jobs**: scheduled jobs and run history endpoints
- **jobs**: job_run table, writer task and daily prune query
- **jobs**: in-memory registry for recurring background loops

### Fix

- **jobs**: honest panic docs, merge panic rows, overdue label
- **jobs**: store every recon run, overlapping runs
- **jobs**: merge repeated passes, clearer notes
- **web**: jobs page status tone, loading state
- **jobs**: filtered prune in tests, index matches sort
- **jobs**: attach the run writer after start, cap every note

## v0.36.0 (2026-12-08)

### Feat

- **dropcopy**: send every execution over the FIX acceptor
- **web**: TCA, statements and drop copy admin pages
- **statements**: csv exports for statements, trades, fees with an audit row
- **dropcopy**: session table, queue trigger and admin API (migration 0097)
- **tca**: per-order and per-strategy slippage store, sweep and API
- **statements**: daily portfolio statement from the position input list
- **tca**: slippage, interval VWAP and weighted aggregation
- **tca**: store an arrival price on every order (migration 0096)

### Fix

- **dropcopy**: drop the unenforced address list, sanitise fields, safer delete
- **tca**: one arrival reason, drop state-dependent sweep test
- **web**: reset loaded statement, edit logout toast, tca range check
- **statements**: plain rows in trade and fee csv
- **dropcopy**: symmetric CompID check, restart only on session change
- **statements**: list allocation and reported fees, one snapshot
- **tca**: store unmeasurable orders, not_measured status
- **tca**: skip zero-price and zero-volume bars
- **tca**: mid at stop trigger, stamp released exit legs

### Refactor

- **csv**: share the csv helpers of the allocation report

## v0.35.0 (2026-12-08)

### Feat

- **web**: algo section in the ticket and parent rows with children in the blotter
- **algos**: cancel and kill stop the schedule and the working children
- **algos**: supervised scheduler that works a parent over its window
- **algos**: parent progress, average price and slippage
- **algos**: place each slice once as a gated child order
- **algos**: algo parent orders, gated for the full size at placement
- **algos**: volume curve and market volume from stored bars
- **algos**: algo order and slice tables (migration 0095)
- **algos**: pure schedule maths for TWAP, VWAP and POV

### Fix

- **algos**: re-send cancels on kill, keep cancel status codes, show warnings
- **algos**: kill cancels orphaned children, report child cancel failures
- **web**: whole-second slices, clearer algo hints
- **algos**: cancel children of a filled parent, capped final child
- **algos**: lock the algo parent first, guard done on cancel
- **algos**: resend unrouted children, refusals from order state
- **algos**: fresh arrival price, reset on approval, count orphaned children
- **algos**: built bars for pov, skip partial sessions, weekend-safe volume check
- **algos**: slice child id unique, store guards
- **algos**: vwap curve across sessions, visible fallbacks

## v0.34.0 (2026-12-08)

### Feat

- **web**: allocate option in the ticket, block rows and the allocation report
- **allocations**: allocation report as JSON and CSV
- **allocations**: a kill on a child cancels its open blocks
- **allocations**: block orders with a plan, each child checked at placement
- **allocations**: allocate terminal blocks once at the final average price
- **allocations**: plan tables and store (migration 0094)
- **allocations**: exact split rules for block orders

### Fix

- **allocations**: test-scoped sweeps, late-fill loop resilience
- **web**: block flag on blotter rows, csv via the api client
- **allocations**: report query params, booked status, csv download
- **allocations**: one lock order for block gates, child checks in the audit
- **allocations**: atomic failure alert, flag late fills
- **allocations**: staging sign check, authz before lock, no self-targets
- **allocations**: plan store guards and indexes
- **allocations**: fail closed on overflow, exact unit conversion

### Refactor

- **allocations**: one booking path, terminal-only manual allocation

## v0.33.0 (2026-12-08)

### Feat

- **web**: approvals queue and blotter status
- **api**: restricted list returns instrument names
- **web**: compliance admin screens
- **api**: compliance settings and approvals routes
- **compliance**: approve, reject and expire held orders
- **orders**: pending_approval status and hold at placement
- **compliance**: restricted list and portfolio rules in the order gate
- **risk**: compliance tables and pure rules

### Fix

- **web**: approvals nav for approvers, symbols in the queue
- **compliance**: keep restrictions on removed instruments, guard stale saves
- **api**: empty approvals list for non-approvers
- **approvals**: refused placement, unsettled sends, reject reason
- **compliance**: closing orders are never held for approval
- **compliance**: siblings are not working sells, record roll decisions
- **risk**: closes pass restrictions, long only counts working sells

## v0.32.0 (2026-12-08)

### Feat

- **web**: advanced order ticket with stops, trailing and brackets
- **orders**: send native bracket and OCO as one venue group
- **gateway**: submit_group for native bracket and OCO
- **orders**: bracket and OCO linked by the OMS
- **stops**: watcher, trigger and restart for synthetic stops
- **stops**: pure trigger and trailing rules
- **orders**: synthetic stops stored as armed orders
- **gateway**: native stop and stop-limit on IBKR TWS, Alpaca and Binance
- **order-entry**: gate order types by manifest, price stops for risk
- **orders**: stop and stop-limit order types and stop_price

### Fix

- **stops**: alert on refused triggers, count live native exits
- **web**: blotter shows synthetic and cancel reason, ticket guards
- **contingency**: native bracket exit rules, alert on unconfirmed groups
- **contingency**: periodic sweep, venue cancel for routed legs
- **stops**: keep unsent stops armed, exclude self from exposure
- **risk**: count suspended orders, price trailing stops at the mark
- **gateway**: refuse stop TIFs and types the venue rejects
- **order-entry**: value stops at their trigger, refuse stops on rolls

## v0.31.0 (2026-12-08)

### Feat

- **web**: kill button, resume control and portfolio limits
- **api**: risk kill, resume, status and portfolio limit routes
- **risk**: scoped kill and manual resume
- **risk**: daily loss watcher on marks and fills
- **oms**: check portfolio state and limits on every order
- **risk**: portfolio limits rules and portfolio risk tables

### Fix

- **risk**: decide reducing orders by quantity
- **risk**: open-order cap counts flips
- **web**: server decides kill scopes, clearer 403 messages
- **api**: kill works without 2FA, limits can be cleared, tighten is logged
- **risk**: kill keeps going after errors and can flatten a halted book
- **risk**: re-check waiver under lock, supervise the watcher
- **oms**: lock order, stale marks and flips in the portfolio gate
- **risk**: fail closed on bad input, integer open-order cap

## v0.30.3 (2026-12-06)

### Fix

- **deps**: react-router 7.18.7 and dompurify 3.5.1

## v0.30.2 (2026-12-06)

### Fix

- **ingest**: adopt into a reported strategy's book
- **binance**: sign the percent-encoded query
- **jobs**: retry daily jobs while a venue is down

## v0.30.1 (2026-12-04)

## v0.30.0 (2026-12-03)

### Feat

- **web**: futures tab, root search, search dialog retired
- contract sources on the data feeds board
- **web**: options tab in Trade
- first contract sources and routes
- chain quotes over the market stream
- derivatives API with on-demand contract loads
- contract store with one identity per market
- contract routing capability for any broker
- **gateway**: contract source capability and OCC symbology
- derivatives markets as reference data

### Fix

- **web**: stuck listing loads, unpriced strategy nets, shared tab parts
- chain query params in the spec, delayed flips on the chain socket
- **db**: check each oms table before the option re-key touches it
- refresh stale conIds; futures tests own their roots
- a contract source says which markets it lists
- offer every granted venue that can route a contract
- **web**: options tab load errors, live-only ticket prices
- **web**: options tab loads on open, marks off the money, ticket restores
- derivatives GET starts no loads
- enable contract listers on their markets, one IBKR mapping
- key futures listings by root, keep good listings, cap loads, split option roots
- keep option roots apart and rebuild merged positions
- route after authz, map conflicts and broker failures, prefer routed venue
- offer brokers that can route a never-routed contract
- derive options-on-futures markets per futures venue

### Refactor

- drop the old option chain endpoints
- catalog loads no longer seed option chains

## v0.29.0 (2026-12-02)

### Feat

- **web**: price source in the trade header

## v0.28.1 (2026-12-02)

### Fix

- **compose**: always pull the oms image on deploy

## v0.28.0 (2026-12-02)

### Feat

- currencies admin page and missing Binance quote assets

## v0.27.1 (2026-12-02)

### Fix

- **docker**: give the cockpit build stage the root Cargo.toml

## v0.27.0 (2026-12-02)

### Feat

- **web**: show the OMS version in the top bar

## v0.26.0 (2026-12-02)

### Feat

- **web**: Hyperliquid-style chart with stored history, indicators and order lines
- **web**: live order book, trades tape and real header in Trade
- per-listing market data stream
- IBKR trade ticks and live bar builder
- **md**: owner priority, line preemption and mid-session unsubscribe
- **gateway**: live trades and book hub, Binance trade and depth streams
- market bars service with gap fill across ranked products
- **gateway**: IBKR and Databento bar history
- **gateway**: bar sources and Binance klines history
- market_bar store with tiered retention
- **gateway**: bar sizes, buckets and aggregation

### Fix

- **web**: reload chart history on reconnect and at a new daily candle
- **venue-sources**: forget bar coverage when a venue's sources change
- **market**: live bars honour data plans; free unused bar channels
- **market**: backfill watched listings' closes; test on the test database
- **bars**: keep partial history, short pacing waits, resolve IBKR listings
- **web**: venue-session VWAP, chart handle and history fixes
- **web**: latch book tick per listing, reset on reconnect, enforce ordering
- market stream skips unentitled products, rate-limits backfill
- store built minutes only from signalled trade streams
- rank live bar sources, store only whole streamed minutes
- **md**: cancel IBKR lines before opening, listings follow wanted set
- **gateway**: drain buffered quotes when a feed session ends
- bar coverage stops at newest bar, shared fetch outcome
- **gateway**: IBKR futures history uses all hours
- **gateway**: UTC-aligned IBKR hourly bars, bar pacing cap, chunked Databento bars
- dedupe duplicate bar keys in one upsert batch

### Refactor

- **web**: fold live feeds into data sources, drop reorder hint

## v0.25.0 (2026-12-01)

### Feat

- **web**: data plan in the connection drawer and the data feeds board
- **market-data**: data feeds board shows entitlements
- **market-data**: store and resolve connection data plans
- **ibkr**: report per-venue market data entitlement from quote lines
- **alpaca**: declare data plans and detect SIP access
- **gateway**: data plan model, observations registry and connector hooks

### Fix

- **web**: drawer shows plan labels and evidence beside a manual plan
- **market-data**: board covers and instrument check follow entitlements
- **market-data**: data plan evidence survives races, blips and manual plans
- **web**: show observed data plan evidence read-only in the drawer
- **ibkr**: bind entitlement observations to the session's connection

## v0.24.2 (2026-12-01)

### Fix

- **web**: drop the Connect a feed button from data feeds

## v0.24.1 (2026-12-01)

### Fix

- **web**: data feeds rows warn only when a venue has no price

## v0.24.0 (2026-11-30)

### Feat

- **web**: data feeds rows show sources in use, drag to reorder, add from a picker

## v0.23.0 (2026-11-30)

### Feat

- **market-data**: list Databento's datasets on their venue rows

## v0.22.0 (2026-11-30)

### Feat

- **web**: pick the instrument once, in the trade header

## v0.21.1 (2026-11-30)

### Fix

- **web**: show which IBKR search results were added

## v0.21.0 (2026-11-30)

### Feat

- **web**: name the price source on closes and explain it on hover

## v0.20.0 (2026-11-30)

### Feat

- at-close labels, Day P&L dash, European calendars, docs
- **cockpit**: data sources board and price provenance
- **admin**: per-venue data source API
- **positions**: explainable marks; drop the previous-close poller
- **md**: exchange and IBKR closes; IBKR live quotes
- **closes**: official closes per session, backfilled on first hold
- **valuation**: mid, last, close or no price
- **marks**: rank quotes by the listing's own venue
- **md**: data products and per-venue source policy
- **db**: per-venue sources, daily closes, calendar open time

### Fix

- **ibkr**: keep dots in market data farm names
- **ibkr**: broken market data farms survive a quote session restart
- **ibkr**: a broken market data farm is not a live stream
- **pricing**: at close reads the session's own last mark
- **market-data**: refresh on the clock, seed new venues, clear stale refusals
- **pricing**: at-close rung, quiet-book freshness, live-stream failover
- **closes**: backfill and schedule the Day P&L baseline session too
- **cockpit**: turn sources on/off, honest move counts, ticking ages
- **admin**: serialise venue saves, stopped status, covers-nothing note
- **positions**: no Day P&L baseline when valued at it; 503 without calendars
- **md**: refuse only the erroring IBKR line, pace TWS messages
- **md**: resubscribe IBKR lines, free capped lines, clear no-price
- **closes**: backfill waits for the close delay, skip no-source venues, batch checks
- **valuation**: treat calendars without open time as 24/7, guard bad closes and future marks
- **marks**: seed new venues at runtime, clear marks of disabled products, last-only reads as no mark
- **db**: give every calendar with a close an open time

## v0.19.0 (2026-11-26)

### BREAKING CHANGE

- IBKR TWS connections need a Gateway address: run IB
Gateway or TWS yourself and set its host:port in the connection's
credentials.

### Fix

- **streams**: review fixes for stream status and the IBKR heartbeat
- **streams**: cockpit shows live/connecting/down/stopped with check and retry times
- **streams**: one status set for every stream, with a real heartbeat
- **ibkr_tws**: the credential test says whether IB Gateway is up and logged in
- **ibkr_tws**: no instrument-universe prompt after saving credentials

### Refactor

- **ibkr_tws**: connect only to a gateway you run; drop OMS-managed Docker

## v0.18.0 (2026-11-25)

### Feat

- **compose**: optional ib-gateway service; docs
- **ibkr_tws**: connect to an external IB Gateway
- **ibkr_tws**: gateway address field
- **credentials**: optional credential fields

### Fix

- **ibkr_tws**: tie external gateway to environment; capped compose restarts

## v0.17.0 (2026-11-25)

### Feat

- **futures**: spread tick, server-side roll targets, ack needs trade right
- **cockpit**: futures roots in search, roll badge, alerts and roll dialog
- **orders**: derive a roll parent's fill progress from its legs
- **ingest**: book leg fills to children, cascade parent closes, recon exemptions
- **ibkr_tws**: route rolls as one BAG order with directional legs
- **orders**: futures roll as parent order with two leg children
- **alerts**: generic alert channel and futures roll warnings
- **order-entry**: refuse instrument classes a connector cannot trade
- **futures**: front-month resolution and roots endpoint
- **futures**: daily IBKR contract sync for future roots
- **ibkr_tws**: map FUT and OPT contracts to catalog instruments
- **ibkr_tws**: generic security types in contract lookup and routing
- **db**: futures reference data (XCME, future_root, future_spread)

### Fix

- **futures**: lock roll parent before its leg, per-symbol prev close, keep spreads and futures out of stock paths
- **orders**: roll review round 1
- **futures**: summary for the roots operation
- **ibkr_tws**: futures never join a same-named stock; drop stray backup file
- **ibkr_tws**: drop combo executions on the live stream; price futures by local symbol on a cold cache
- **ibkr_tws**: key fills by localSymbol so futures expiries stay apart
- **ibkr_tws**: futures last-trade time, prev_close sec type, strict multiplier
- **db**: perpetuals are derivatives; seed USD for fresh installs

### Refactor

- **positions**: dispatch valuation on instrument class

## v0.16.1 (2026-11-25)

### Fix

- **docker**: default OMS_PUBLIC_BASE_URL so compose starts as documented

## v0.16.0 (2026-11-25)

### Feat

- **web**: API page under the Trading admin tab
- **cockpit**: users list with side editor, orders portfolio filter always shown
- **cockpit**: light theme, logo in app font, brand folder
- **cockpit**: groups picker and separate default grants
- **cockpit**: simplify admin navigation
- **cockpit**: portfolio Info and History tabs
- **admin**: audit portfolio changes and expose history
- **cockpit**: portfolio access editor, hide ungranted features
- **cockpit**: groups and grants editor
- **grants**: admin grants API
- **authz**: enforce access grants
- **access**: person-level portfolio access
- **grants**: default and group access grants
- **cockpit**: portfolio grants replace accounts
- **orders**: enforce trading grants
- **grants**: store and admin API, venue grants route orders
- **grants**: generic grant model and check
- **admin**: new portfolio gets its own view group
- **groups**: delete an archived strategy's group
- **cockpit**: order entry and book on the left, entry above book

### Fix

- **cockpit**: guard blotter owner check, await list before select
- **cockpit**: keep group drafts and confirm discard
- **grants**: preview from is null when not granted
- **authz**: deny grants to unknown principals; grant strategy owner group
- **access**: only people can hold person-level access
- **grants**: return 500 instead of panicking; test every kind has a spec arm
- **grants**: backfill venue grants for existing portfolio accounts
- **cockpit**: require IBKR account before saving grants
- **recon**: stable shared-account representative and sibling attribution rules
- **recon**: shared venue account resolves to one row
- **orders**: grant-based tests, strategy and adoption coverage
- **grants**: account code clash is a 409, tighter tests
- **grants**: single per-kind spec and fail-open tests

### Refactor

- move cockpit to clients/web; fix palette check
- remove instrument enrichment and OpenFIGI symbology
- remove co-located strategies

## v0.15.1 (2026-11-23)

## v0.15.0 (2026-11-23)

### Feat

- **cockpit**: order book shows 7 levels per side
- **reported**: archiving closes the strategy portfolio
- **cockpit**: collapsible Trade and Admin groups, Admin at sidebar bottom
- **cockpit**: chart and tabs share the left column on trade entry
- **cockpit**: resizable trade entry panels
- **cockpit**: search-and-select portfolio picker on orders and portfolios
- **cockpit**: command-style instrument search on trade entry
- **reported**: archive a reported strategy
- **cockpit**: jobs and events pages with sample data
- **cockpit**: portfolios page
- **cockpit**: orders page
- **cockpit**: API keys page under Trade
- **cockpit**: strategies page
- **cockpit**: Binance-style trade entry page
- **cockpit**: price chart and order book components
- **cockpit**: sample market data source
- **cockpit**: shadcn sidebar shell with Trade and Admin groups
- **reported**: expose token_active on strategy status
- **cockpit**: reported strategies page and reported breaks
- **reported**: status, fills and batches views
- **groups**: protect strategy-owned groups
- **recon**: adopt and dismiss reported breaks
- **reported**: fill ingest endpoint
- **positions**: include reported fills in replay
- **reported**: trader-created reported strategies with tokens
- **db**: reported strategy schema

### Fix

- **cockpit**: admin group back under the main pages
- **cockpit**: taller trade panel minimum so book and ticket never scroll
- **cockpit**: keep order book readable above the ticket
- **cockpit**: fixed order book and ticket split on trade entry
- **cockpit**: shorter price chart on trade entry
- **cockpit**: keep every depth level distinct for low-priced instruments
- **reported**: composite fills cursor, bound status gaps
- **recon**: pin rebooked reported fills to their portfolio, 409 on mapping conflict
- **reported**: sha-256 reporting tokens, refuse orders into reported portfolios

## v0.14.0 (2026-11-19)

### Feat

- **compose**: host port from OMS_PORT (default 3001) (#60)

## v0.13.0 (2026-11-19)

### Feat

- trade times and observed external orders (#59)

## v0.12.0 (2026-11-19)

### BREAKING CHANGE

- IBKR TWS now connects with master_client_id (default 0); orders still working under the old client id 1 are no longer seen — cancel and re-place them before upgrading; set IB Gateway's "Master API client ID" to see other API clients' orders.

### Feat

- external orders and execution reconciliation (#56)

## v0.11.0 (2026-11-17)

### Feat

- **ui**: admin API page manages any user's keys (#53)

## v0.10.1 (2026-11-17)

### Feat

- **release**: attach compose.yaml pinned to the release image (#52)

## v0.10.0 (2026-11-17)

### Feat

- run the Docker image from env vars alone (#48)
- **ui**: one web app on shadcn/ui, replacing the cockpit and trader app (#46)
- **auth**: named users, roles, local accounts with MFA and optional SSO (#30)
- **fees**: book venue fees on fills (#28)

### Fix

- follow-ups from #46 that missed the merge (#49)
- **reload**: apply REST Binance credentials without a restart (#29)

## v0.9.0 (2026-11-10)

### Feat

- **cockpit**: import IBKR instruments from the broker connection
- **cockpit**: import IBKR instruments from a CSV or search
- **ibkr**: refresh imported instruments nightly
- **ibkr**: import instruments from a CSV, resolved by conId
- **ibkr**: orders and fills over the TWS API
- **ibkr**: a TWS client seam over ibapi
- **ibkr**: run and adopt the IB Gateway container
- **ibkr**: TWS API connector skeleton and exchange map
- **positions**: totals per currency
- **risk**: per-currency notional and a per-venue price-band exemption

### Fix

- **ibkr**: apply live paper test findings
- **ibkr**: address the final branch review
- **ibkr**: cap import requests, stop listing IBKR_TWS as a loadable universe
- **ibkr**: replay-safe catch-up, retry docker outages, unknown fills reconcile
- **ibkr**: TWS client time zones, order refs, prev close and quantities
- **ibkr**: harden gateway env file and adoption checks
- **ibkr**: correct Toronto/Tokyo exchange codes and docs url
- **risk**: do not hold or refuse a band-exempt order for a missing quote
- **colo**: keep the testnet demo's state outside the checkout

## v0.8.0 (2026-11-10)

## v0.7.1 (2026-11-07)

### Feat

- **colo**: a one-command Binance testnet demo, and its docs
- **cockpit**: show a co-located runtime's status and its operator actions
- **colo**: a runtime takes its epoch from the OMS's bootstrap
- **colo**: record a verified runtime stop without retiring
- **colo**: settle a lost submit as never accepted once its window passes
- **colo**: reconcile venue inventory and stop orders on a shortfall
- **colo**: flag a deployment kill the runtime has not cleared in time
- **colo**: retry booking inbox events in the background
- **colo**: configure the fee allowance per deployment
- **colo**: record runtime acknowledgements and recovery status
- **runtime**: acknowledge kill, enable and policy; report recovery
- **runtime**: checkpoint and compact the journal automatically
- **runtime**: checkpoint journal record; compaction requires one
- **runtime**: checkpoint and restore the book
- **runtime**: inject v2 link and wire control/reporting
- **runtime**: add embedded runner and replay reporter
- **colo**: add durable event inbox and asset ledger
- **runtime**: add recovery barrier and policy authority
- **colo**: register durable deployments and bootstrap
- **link**: add versioned v2 control and event protocol
- **runtime**: add durable local journal
- **runtime**: add deterministic reservation and execution reducer
- **gateway**: expose Binance runtime recovery contract
- **risk**: share pure pre-trade evaluator

### Fix

- **colo-runtime**: match a fill made before a crash lost the submit answer
- **colo-runtime**: keep the event sequence across restarts
- **colo-runtime**: stay ready across an OMS reconnect
- **colo-runtime**: resume trading after an enable
- **colo-runtime**: let the OMS's kill record decide after a restart
- **colo-runtime**: acknowledge the bootstrap's policy revision
- **binance**: a cancel of an order no longer open is no-such-order
- **colo**: count a v2 runtime's control connection as its link
- **binance**: send prices and quantities without float noise
- **runtime**: resync after the venue feed returns
- **runtime**: never reuse order ids from an earlier journal
- **runtime**: refuse orders on missing prices or an unhealthy feed
- **link**: validate runtime control through the v2 session
- **runtime**: recover from the latest checkpoint and end with one
- **runtime**: release orders dropped before they are sent
- **runtime**: record why admission stopped; settle unclear orders
- **runtime**: retry cancels and send the ones asked for in flight
- **runtime**: kill cancels every working order
- **runtime**: deliver authority and restore ready transitions
- **colo**: harden freshness, cursors, fees and link ownership
- **runtime**: close review safety gaps

### Refactor

- **example**: run reference strategy on embedded runtime
- **colo**: move example to shared risk evaluator
- **risk**: route OMS admission through shared evaluator

## v0.7.0 (2026-11-06)

### Feat

- **colo**: reference market maker, FIX-free gateway build, co-located strategy docs
- **colo**: control link, kill that keeps fighting, unmonitored and order-rate alarms
- **colo**: follow co-located accounts and book their fills as external orders
- **strategies**: co-located mode, follow credential and control settings in the registry
- **colo-link**: control-link protocol and client with a dead man's switch
- **colo-risk**: in-memory pre-trade checks for co-located strategies
- **recon**: orders stuck in submitted are settled from what the venue says
- **orders**: orders refused before they leave are stored as rejected, with the reason
- **cockpit**: strategies page with kill, enable, flatten; FIX and REST docs for strategy developers
- **strategies**: kill, enable and flatten; cancel on disconnect and at boot; stopped strategies lose REST
- **strategies**: execution reports to strategies from the order lane, replayed on logon
- **strategies**: FIX acceptor for strategies — logon, new order, cancel, status, security list
- **strategies**: strategy orders take the one order path with limits, price band and a wait for the first quote
- **strategies**: strategy registry with FIX logon identity and connections
- **md**: OPRA runs under the market data gateway; the mark router's only feeder is the gateway
- **md**: the market data gateway runs every feed from the core's subscriptions
- **engine**: one order-engine task books every execution event; recon goes through it
- **engine**: inbound execution contract and pure booking plan
- **ui-updates**: an open live-updates socket keeps its session alive and ends with it
- **cockpit**: blotter, positions and watchlist update live instead of polling
- **cockpit**: live-updates socket invalidates stale trade queries
- **bus**: allocation transfers publish position changes
- **ui-updates**: /updates websocket forwards conflated bus notices
- **ui-updates**: conflate bus events into UI notices
- **kafka**: publish positions from every position write, so transfers reach oms.positions
- **kafka**: outbox bridge publishes from the event store, catching up after outages
- **kafka**: ordered at-least-once delivery with outage logging
- **kafka**: map outbox events to orders, fills and positions records
- **kafka**: durable outbox queued by an order_event trigger
- **bus**: mark router publishes accepted marks on the price lane
- **bus**: publish committed order events and position changes on the order lane
- **event-store**: return global positions from append
- **bus**: in-process event bus with order and price lanes
- **okx**: credentials, venue entry, registration, reload and docs
- **okx**: private orders stream and public tickers feed
- **okx**: v5 REST adapter, spot catalog, order entry and recon reads
- **coinbase**: register, reload and stream Coinbase connections
- **coinbase**: public ticker feed marks Coinbase instruments
- **coinbase**: user stream turns cumulative order state into fills
- **coinbase**: credentials, live-only venue, catalog sync and docs
- **coinbase**: spot order entry, recon reads and daily stats
- **coinbase**: Advanced Trade adapter core and spot catalog

### Fix

- **colo**: fixes from the testnet end-to-end run
- **colo-link**: serve the control link with rustls
- **colo**: phase 8 review fixes — gap recon, kill sweep, dead man from the OMS
- **gateway**: ambiguous venue answers are unknown, not rejects; stuck orders keep their venue id
- **orders**: a broker's reject is booked through the order engine; a transport error waits for recon
- **fix-acceptor**: a restart frees the old sessions before the new ones register; session events no longer log passwords
- **strategies**: an acceptor with no strategy yet waits for a restart instead of failing
- **strategies**: review fixes — queued FIX reports, in-flight orders on kill, finite prices, per-field limits, ordered requests
- **md**: a carried-forward connection keeps its previous-close source on reload
- **connectors**: show flag defaults in redaction, refuse another kind's credential, tighten the boundary guard
- **engine**: recon books only through the engine; per-connection coalescing recon; contain booking panics
- **ui-updates**: never cancel in-flight refetches; heartbeat and watchdog catch dead sockets
- **kafka**: keep warning while the outbox is held back, naming the stuck event
- **bus**: coalesce position-change bursts; document order-lane ordering limits
- **okx**: book fills from cumulative order state; close orders OKX no longer knows
- **coinbase**: price missed fills from the OMS's booked state; refuse non-LIVE Coinbase connections

### Refactor

- **orders**: submit and cancel move into one order path the REST handlers call
- **md**: previous closes come from a market-data registry, not the order adapter
- **gateway**: every connector lives in crates/gateway as one directory; the OMS keeps the database side
- **connectors**: FIX start-up and feed wiring move into each connector; the FIX engine and feed driver name none
- **gateway**: new gateway crate holds the execution contract, adapter trait and stream supervision
- **connectors**: credential forms, universes, daily stats and public feeds come from connectors
- **reload**: register connections and restart their streams through connectors
- **connectors**: manifests own each venue's copy, fields and environments
- **credentials**: generic stored credentials parsed by each connector
- **fix**: FIX sessions emit execution events to the order engine
- **streams**: emit execution events to the order engine instead of booking
- **kafka**: drop the direct publish path; connectors no longer carry a Kafka client
- **feeds**: subscribe to the order lane instead of per-feed doorbells

## v0.6.5 (2026-11-03)

### Feat

- **risk**: cap the value of one order per broker connection
- **bybit**: register, reload and stream Bybit connections
- **bybit**: private order and execution stream
- **bybit**: credentials, venue entry, catalog sync and docs
- **bybit**: spot order entry, recon reads and daily stats
- **bybit**: v5 REST adapter core and spot catalog
- **cockpit**: pick a venue from a list and get guided to its credentials

### Fix

- **db**: drop max_order_value again for databases that applied 0029
- **bybit**: book fills a cancel overtook before closing the order

## v0.6.4 (2026-11-03)

### Feat

- **cli**: oms status shows what runs on this machine and where
- **cockpit**: deactivate and reactivate principals, portfolios, accounts and broker connections

## v0.6.3 (2026-11-02)

### Feat

- **docs**: theme switch for phones on the landing page

### Fix

- **docs**: keep the landing page black in the middle on phones
- **deps**: rustls 0.23.46 and form-data 4.0.6 for Dependabot alerts

## v0.6.2 (2026-11-01)

### Feat

- **install**: ask before adding ~/.local/bin to PATH in a shell startup file

## v0.6.1 (2026-10-30)

### Feat

- one colour palette, black dark mode, broker carousel on the landing page
- **install**: add ~/.local/bin to PATH in the shell startup file
- **cockpit**: redirect the site root to /cockpit/

### Fix

- **cockpit**: replace the remaining blue with the brand orange

## v0.6.0 (2026-10-30)

### Feat

- Homebrew and Docker install channels; Bun-style Installation page (#26)

### Fix

- **release**: download only the binaries, not docker build records

## v0.5.0 (2026-10-29)

### Feat

- **init**: guided oms init and one Getting started page (#25)

### Fix

- **jobs**: retry a job insert whose blocker vanished; serialize job DB tests

## v0.4.0 (2026-10-29)

### Feat

- **cockpit**: instrument universe status, load actions, post-save prompt
- **cockpit**: jobs indicator and Task Center
- **api**: job list/detail; backfill and expiry sweep run as jobs
- **api**: broker connection universe status and load endpoints
- **jobs**: universe loads run as jobs; boot loads per connection
- **jobs**: persisted background job records
- **docs**: light-scheme variant of the landing grain background
- **docs**: high-resolution grain background on the landing page
- **docs**: gradient background on the landing page, dark mode only
- **docs**: cURL, Python and Rust samples in the API reference

### Fix

- **jobs**: no stuck jobs, one universe writer per connection, no boot re-runs
- **docs**: list test files explicitly for node --test

### Refactor

- **setup**: universe load callable with progress, CLI wraps it

## v0.3.0 (2026-10-29)

### Feat

- **docs**: publish the Starlight site as the whole Pages site; remove site/
- **docs**: port the architecture page and OPRA walkthrough
- **docs**: generate the API reference from docs/openapi.json
- **docs**: Starlight site skeleton with splash home and install.sh
- **config**: find oms.toml from any directory
- **cli**: `oms update` — replace the binary with a verified release

### Fix

- **docs**: address final review — Node floor, duplicate operationId, old URLs, accuracy
