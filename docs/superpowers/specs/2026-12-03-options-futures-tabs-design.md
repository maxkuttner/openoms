# Options and futures in Trade (contracts capability)

## Intent

Today options are reached through a separate search dialog ("Options chains and
combos…"), and only for underlyings whose chain was loaded from a terminal
(`oms setup sync-broker --broker alpaca --underlyings …`). On a fresh install nobody
can find options at all. Futures have their own IBKR roots sync, unrelated to the
Data feeds board.

The user wants it to work like a retail trading screen: **pick the underlying once in
the header, and see its options (and futures) in a tab next to the chart**, with
contracts appearing by themselves. It must stay flexible like market data: the user
decides on the Data feeds board who relays which market, and the same model must
cover futures. Visual design approved on the design board, artboard
**Trade · Options & futures** (`TradeDerivatives.dc.html`) with its note.

## The rule (decided with the user)

**The market is the source of both its contracts and its prices; providers are only
relays of that market.** Same rule as stocks and SIP (marks-and-closes spec):

- US listed equity options are one market, **OPRA** (consolidated). IBKR, Databento
  and Alpaca relay the same OPRA data; the Data feeds order picks *who delivers it*,
  not *whose price*.
- CME futures: market CME, relayed by IBKR (later Databento GLBX).
- Binance options / Binance USD-M futures are their own markets; Binance is market and
  only relay ("direct"). Never another market's price on a contract.
- Labels read market first, relay second: `US listed options (OPRA) — via IBKR · Delayed`.

## Goals

1. **Header picks the underlying; tabs follow what exists for it**: `Chart`,
   `Options` for **every instrument that can have options** (see Decided by the user),
   `Futures` for futures roots and contracts. Several markets for one underlying → a
   venue switch inside the tab. When none exist the tab stays and says
   **"No options available for <symbol>"**.
2. **Options tab**: expiry chips; calls | strike | puts grid (bid, ask, last), in-the-
   money side shaded, at-the-money row marked; `Single | Strategy` switch (strategy uses
   the existing strategy ticket and combo builder); market/relay line with Delayed badge.
3. **Futures tab** (shown when the pick is a futures root or contract): contract months (and perpetuals where the market has them): contract,
   expiry, bid, ask, last, basis to the front month.
4. **Click a bid/ask (or a futures row)** → that contract goes on the order ticket
   (buy at the ask, sell at the bid); `← back to <underlying>` returns.
5. **Contracts appear by themselves**: opening the tab for an underlying whose chain the
   OMS doesn't have yet loads it on demand (background job, the tab shows progress) and
   keeps it fresh (new expiries/strikes; expired contracts drop out via the existing
   expiry sweep).
6. **New product capability `contracts`** on the Data feeds board, next to bars, trades
   and depth: the products of a derivatives venue that can list its contracts. The first
   one in that venue's order supplies the chain. A venue with none shows "No contract
   source for <market>: set up a source" (tab and board).
7. **First contract source: IBKR**, for US listed options (OPRA venue) and CME futures
   (folding the existing futures-roots sync into this capability). **Alpaca** becomes a
   second options contract source through the same capability (its existing loader).
8. Quotes on the grids come from the venue's products in Data feeds order with data plans
   applied — unchanged pricing rules (marks, `/market/stream`, entitlement).

## Non-goals

- Binance options and USD-M futures (new connectors incl. order entry): a separate
  project that plugs into the `contracts` capability.
- Databento as a contract source (definition schema): later, same capability.
- Greeks, implied volatility, payoff charts beyond the existing strategy ticket.
- Changing how option or futures orders route (existing IBKR/Alpaca routing stays).
- Streaming every chain cell live by default (see Decided: visible-row quotes).

## Anti-goals

- A contract priced or listed from another market.
- A chain that silently shows nothing: missing source, loading, delayed and "no
  quotes" must each say so.
- Loading whole option universes or hammering IBKR pacing (chains load per underlying,
  on demand; quote lines respect IBKR's caps and priorities).
- Expired contracts offered for trading.

## Constraints and current state

- `instrument` + `instrument_derivative` (underlying_id / underlying_symbol, option_kind,
  strike, expiry_date, expires_at) already hold option and futures contracts; options are
  found by `has_options` (instruments_api) and `/instruments/options/expiries|chain`.
- `InstrumentSearchModal` (options step, strategies), `StrategyTicket`, the header
  `InstrumentPicker` (`/`), `useMarketStream`, `/marks` exist (Trade project 2).
- Futures: `src/futures/sync.rs` syncs IBKR roots daily (`sync_roots`), with roll support.
- Data feeds: `Product` declares `bars/trades/depth` (gateway `md/products.rs`); venue rows
  and order in `venue_source`; data plans entitlement per connection/product/venue.
- IBKR: `TwsClient::contract_details`, pacing limiter, 90 quote lines with owner
  priorities (held > orders > viewed > watchlist).
- Single user, pre-release: no compat shims; replacing the search dialog's options step
  is allowed.

## Approaches

- **A. Contracts capability on Data feeds products (chosen).** Each derivatives venue's
  contract list comes from the first capable product in its order; quotes from the
  venue's products as today. One model for options and futures, configurable where the
  user already configures market data.
- B. Per-connector "chain loaders" configured per underlying (today's terminal command,
  plus a UI). Simple, but a second configuration surface and no tie to venue ordering.
- C. Fixed source per asset class (options always IBKR, …). Least work, but not flexible,
  which the user explicitly wants.

## Design (decided parts)

**Venues for derivatives.** Option contracts of US equities carry venue `OPRA` (one
listing per contract, consolidated); CME futures carry their exchange MIC (XCME, …) as
today. The Data feeds board shows these venues as rows like any other.

**Capability and loader.** `Product.contracts: &[ContractKind]` (`Options`, `Futures`).
A `ContractSource` trait (gateway, next to `BarSource`/`CloseSource`) lists contracts
for an underlying on a venue: expiries, strikes, rights, multiplier, contract id;
registered per product like bar sources. The OMS upserts them as instruments +
`instrument_derivative` + `broker_instrument` (routing) rows.

**On-demand load.** `GET /instruments/{id}/derivatives` returns, per derivatives venue
listing the underlying: market label, relay (first capable product), status
(`ready` | `loading` | `no_source` | `not_listed`), and expiries. Opening a tab with
`ready`=false starts a load job (deduped per underlying+venue); the tab polls or listens
for the job. Chains refresh daily for underlyings someone viewed or holds.

**Quotes on the grid.** Only the visible expiry's rows near the money (±N strikes,
default 10 around ATM) get live quotes: subscribed as owner `view:<id>` at `Viewed`
priority while the tab is open, released with the usual grace. Others show last mark or
"—". Click-through and ticket use the existing stream/marks.

**UI.** As on the artboard: tabs in the market panel, venue switch, expiry chips, chain
grid, futures table, market/relay line, no-source notice; the search dialog's options
step is replaced by the tab (combos move to the tab's Strategy mode).

## Decided by the user

- Visual design: the design board artboard Trade · Options & futures, market first and
  relay second in every label.
- **Futures tab follows the future itself (A):** picking a futures root (`ES`) or any of
  its contracts shows that root's months (and perpetuals where a market has them).
  Picking SPY or the S&P index shows no futures; no root-to-underlying link is added.
  Basis is measured against the front month. Roots stay curated in `future_root`.
- **Options tab on everything that can have options:** stocks and securities that may
  carry options always show the tab; when none are listed it says **"No options available
  for <symbol>"** (also when no contract source exists, it says which source to set up).

## Decided (Claude's calls; the user may correct)

- Which instruments "can have options": stocks, ETFs and ADRs, indices, futures (options
  on futures), and crypto spot pairs on markets that list crypto options. Excluded: the
  options themselves, FX spot and bonds for now. Whether a given one actually has
  options is learned from the contract source when the tab opens (no probe on every
  header pick, for IBKR pacing).
- **One identity per option:** the OCC symbol on venue `OPRA`, deduped on it across
  sources. Each broker that can trade OPRA options gets its `broker_instrument` routing
  derived from the OCC symbol (IBKR conId resolved on demand at order time if not
  loaded from IBKR), so a chain loaded via IBKR is tradable through Alpaca and vice versa.
- **Alpaca on the OPRA row is contracts-only** (it has no OPRA quote feed in the OMS). A
  chain with no entitled quoting product shows "No quotes for this market: set up a
  source" instead of prices.
- **IBKR options move to venue OPRA:** IBKR covers the OPRA row for quotes (lines still
  via SMART). A migration re-venues existing IBKR US equity option instruments to OPRA
  (pre-release, no compat shims).
- **Search dialog retires:** the header search also finds futures roots (`ES`); options
  and futures steps move into the tabs, combos into the Options tab's Strategy mode.

- Scope: IBKR (options on OPRA, CME futures) and Alpaca (options) as contract sources;
  Binance derivatives and Databento later.
- Live quotes only for the visible expiry, ±10 strikes around the money (IBKR line caps).
- Chain refresh: on demand + daily for viewed/held underlyings.
- The existing futures-roots sync becomes IBKR's futures `ContractSource`; its daily job
  stays as the refresh.

## Left to the builder

- Exact `ContractSource` signature and IBKR calls (`reqSecDefOptParams` vs contract
  details per expiry) within pacing.
- How strategy mode reuses the strategy ticket and combo templates.
- Job/progress wiring for the on-demand load.
- Grid virtualization for long chains.
