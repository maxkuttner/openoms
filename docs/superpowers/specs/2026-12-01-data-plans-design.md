# Data plans (what market data a connection is entitled to)

## Intent

Providers sell market data in plans: Alpaca Basic (IEX) vs Algo Trader Plus (SIP),
IBKR per-exchange subscriptions, Databento per-dataset licences. Today the OMS
cannot tell which plan an account has: Alpaca is hard-coded as free IEX
(`alpaca("iex")` in `crates/gateway/src/md/products.rs`), IBKR's subscription
shows up only indirectly (delayed flag and refusal codes on quote lines), and
Databento's Test only proves the key works for OPRA.

The user wants one way, shared by every connector (broker or data vendor, now and
future), to know what each connection may receive, so the Data feeds board and
pricing reflect the real plan instead of guesses.

## Goals

1. **One shared model.** Every connector can declare its plans and report what a
   connection is entitled to, per venue, at a level: `realtime`, `delayed`,
   `other_market` (prices another market, e.g. IEX only), or `none`.
2. **Detect where possible.** A connector may implement a cheap check that tells
   plans apart (e.g. Alpaca: request recent SIP data; refused on Basic).
3. **Observe at runtime.** A running connector reports what it actually sees
   (IBKR: a line came back delayed, or was refused with 354/10168), so the
   entitlement corrects itself when a plan changes.
4. **Manual choice everywhere.** Each connection has a **Data plan** setting:
   **Auto** (detect and observe) or one of the plans its connector declares.
   A connector that cannot detect offers no Auto (its plans only).
5. **One stored result** per connection, product and venue: level, where it came
   from (`detected` / `observed` / `manual`), the plan name if known, when it was
   last checked, and a short reason. The board's chip status and a product's kind
   (relay vs different market) read from it.
6. **Visible.** The connection's credentials drawer shows the plan and its
   evidence ("Algo Trader Plus · detected 2 min ago", **Re-check**); a board chip
   shows the plan in its details panel.

First connectors: **Alpaca** (detect), **IBKR** (observe). Databento after its
licence check is verified (see Left to the builder).

## Non-goals

- Building the Alpaca live quote feed or the other Databento feeds. Plans only
  decide status and kind; a product with no feed stays "listed only".
- Billing, plan prices, or upgrading plans from the OMS.
- Per-symbol entitlements (one IBKR listing refused while others on the venue
  work stays a per-listing note, as today).

## Anti-goals

- A plan shown as current when the provider has since changed it (stale manual
  or stale detection presented as fact): always show the source and age.
- Detection that costs money or rate budget in a loop: checks are rare and cheap.
- A connector forced to fake detection it cannot do.

## Constraints and current state

- Connections: `broker_connection` and `feed_connection` (natural `code` PK),
  credentials encrypted in the credential store; **Test** exists for both
  (`src/admin.rs` `test_response`, `src/credentials_api.rs` `test_feed`).
- Products are a static registry (`products()`), keyed by product code, with a
  fixed `kind`. Board status comes from `status_of` (`src/venue_sources_api.rs`)
  using stream health, refusals (`ibkr_tws::feed` LineBook) and the latest
  quote's delayed flag.
- Traits are capability-based (`DataProvider` + `LiveQuoteFeed`,
  `FeedSymbology`; `BrokerAdapter`), so a new capability trait fits.
- Single user, pre-release: no compat shims.

## Approaches

- **A. Plans catalog + optional detect + runtime observe + manual override
  (chosen).** Each connector declares plans; `detect()` where the provider allows
  it; running connectors report observations; a per-connection setting overrides.
  Works for every provider shape; self-correcting; the user can always fix it.
- B. Manual choice only. Simple, but goes stale silently when a plan changes, and
  the OMS ignores evidence it already has (IBKR refusals).
- C. Detection only. Fails for providers that expose nothing, and offers no way
  out when detection is wrong.

## Design

**Plans (declared, static).** A connector exposes
`fn plans() -> &'static [Plan]` where
`Plan { id, label, grants: &[(VenueSet, Level)] }` (e.g. Alpaca
`basic` → US equity MICs `other_market`; `algo_trader_plus` → US equity MICs
`realtime`). Plans with per-venue add-ons (IBKR) declare one plan per venue
subscription level, or none if only observation makes sense.

**Detect (optional).** A capability trait, e.g.
`trait PlanDetect { async fn detect(&self, creds) -> Result<Detected, DetectError> }`,
returning the matched plan id and/or explicit venue grants, plus a human reason.
Implemented by Alpaca first. Not implemented = no Auto detection (observation may
still apply).

**Observe (runtime).** A shared sink the running feeds call:
`observe(connection, product, venue, level, reason)`. IBKR reports `delayed` when
a line's market-data type is delayed, `none` on 354/10168, `realtime` on a live
line. Debounced: one write per change, not per tick.

**Store.** `oms.connection_entitlement(connection_code, product, venue, level,
source, plan, reason, checked_at)` PK (connection_code, product, venue), and a
`data_plan` column on each connection table (`auto` or a plan id).

**Resolution per (connection, product, venue).** Manual plan → its grants (source
`manual`). Auto → the newest of detected and observed (source shown). Nothing
known → `unknown`: behave exactly as today.

**Effects.**
- Board status: `none` → **not subscribed**, `delayed` → **delayed** (before any
  quote arrives), `other_market` → **different market**, `realtime` → no change
  (stream health still decides live/down).
- Product kind: `other_market` makes the product a different market for that
  venue; a relay grant makes it a relay (Alpaca with SIP becomes a broker relay on
  the US rows, still "listed only" until its feed exists).
- Pricing: unchanged rules; a different-market or `none` product never ranks.

**When checks run.** Detect on **Test**, on connect, on **Re-check**, and once a
day; never on a loop. Observations whenever the feed sees a change.

**UI.** Credentials drawer of each connection: **Data plan** select (Auto + the
connector's plans), the resolved plan with source and age, **Re-check** when the
connector detects. Data feeds details panel: "Plan: Algo Trader Plus · detected
2 min ago".

## Decided (Claude's calls; the user may correct)

- Levels: `realtime`, `delayed`, `other_market`, `none`, plus `unknown` when
  nothing is known.
- Manual beats Auto; within Auto the newest evidence wins.
- Entitlement is per connection (paper and live IBKR may differ); a product's
  board status takes the best level among its connections for that venue.
- First wave: framework, Alpaca detect, IBKR observe, UI.

## Left to the builder

- Exact trait names and crate placement (gateway vs dataprovider).
- Alpaca's probe: the cheapest SIP request whose refusal is unambiguous (verify
  the error text/status on a Basic key).
- Databento: whether a key's dataset licences can be checked without opening a
  live session per dataset (metadata API vs live auth). Verify before building.
- IBKR: mapping market-data-type callbacks and error codes to observations; which
  venues an IBKR plan list should name.
- Debounce interval for observations; daily re-check scheduling.
