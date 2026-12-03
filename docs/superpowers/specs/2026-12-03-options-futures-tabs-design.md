# Options and futures in Trade (derivatives markets, contracts capability)

## Intent

Today options are reached through a separate search dialog ("Options chains and
combos…"), and only for underlyings whose chain was loaded from a terminal command for
one particular broker. On a fresh install nobody can find options at all. Futures have
their own roots sync tied to one broker, unrelated to the Data feeds board.

The user wants it to work like a retail trading screen: **pick the underlying once in
the header, and see its options (and futures) in a tab next to the chart**, with
contracts appearing by themselves. It must fit **any user and any set of brokers and
exchanges**: more brokers and exchanges that trade options will come, so nothing in the
design may be specific to one provider. Providers plug in through capabilities; markets
are data. Visual design approved on the design board, artboard
**Trade · Options & futures** (`TradeDerivatives.dc.html`) with its note.

## The rule (decided with the user)

**The market is the source of both its contracts and its prices; providers are only
relays of that market.** Same rule as stocks and consolidated tapes (marks-and-closes
spec). Examples, not special cases:

- US listed equity options are one market, OPRA (consolidated); any number of providers
  may relay it, and the Data feeds order picks *who delivers it*, not *whose price*.
- An exchange's own futures or options (CME, Eurex, a crypto exchange's options or
  perpetuals) are each their own market; the exchange itself may be the only relay
  ("direct").
- Never another market's price or contract list on a contract.
- Labels read market first, relay second: `<market> — via <relay> · Delayed`, or
  `<market> — direct`.

## Goals

1. **Header picks the underlying; tabs follow what exists for it**: `Chart`; `Options`
   for every instrument that can have options; `Futures` for futures roots and
   contracts. Several markets for one underlying → a market switch inside the tab. When
   none are listed the Options tab stays and says **"No options available for <symbol>"**.
2. **Options tab**: expiry chips; calls | strike | puts grid (bid, ask, last), in-the-
   money side shaded, at-the-money row marked; `Single | Strategy` switch (strategy uses
   the existing strategy ticket and combo builder); market/relay line with Delayed badge.
3. **Futures tab** (shown when the pick is a futures root or contract): contract months
   (and perpetuals where the market has them): contract, expiry, bid, ask, last, basis to
   the front month.
4. **Click a bid/ask (or a futures row)** → that contract goes on the order ticket (buy
   at the ask, sell at the bid); `← back to <underlying>` returns. The ticket offers the
   brokers that can trade that market for the portfolio (existing venue/account rules).
5. **Contracts appear by themselves**: opening a tab loads missing contracts on demand
   (background job; the tab shows progress) and keeps them fresh; expired contracts drop
   out via the existing expiry sweep.
6. **Markets are data, providers are capabilities**: adding an exchange or broker that
   trades options never needs changes to the Trade screen, the Data feeds board or the
   contract model — only reference data and/or a connector implementing the capabilities
   below.
7. **Data feeds board** shows each derivatives market as a venue row like any other, with
   a **Contracts** badge on products that can list its contracts. A market with none says
   "No contract source for <market>: set up a source" (board and tab).
8. Quotes on the grids follow the unchanged pricing rules: the market's products in Data
   feeds order, data plans applied (marks, `/market/stream`, entitlement).

## Non-goals

- Greeks, implied volatility, payoff charts beyond the existing strategy ticket.
- Streaming every chain cell live by default (see Decided: visible-row quotes).
- New connectors' order entry for markets they can't trade today (those come with each
  connector, plugging into this design).

## Anti-goals

- Anything keyed to a provider's name in the Trade screen, the contract model or the
  routing rules (provider-specific code lives only inside its connector).
- A contract priced or listed from another market.
- A chain that silently shows nothing: missing source, loading, not listed, delayed and
  "no quotes" must each say so.
- Loading whole option universes or exceeding a provider's pacing or line limits
  (chains load per underlying, on demand; quote lines respect each feed's caps and the
  owner priorities held > orders > viewed > watchlist).
- Expired contracts offered for trading.

## Constraints and current state

- `instrument` + `instrument_derivative` (underlying_id / underlying_symbol, option_kind,
  strike, expiry_date, expires_at) already hold option and futures contracts;
  `broker_instrument` holds each broker's routing symbol/id per instrument.
- `InstrumentSearchModal` (options and futures steps, strategies), `StrategyTicket`, the
  header `InstrumentPicker` (`/`), `useMarketStream`, `/marks` exist (Trade project 2).
- Today's loaders are provider-specific: one broker's option-chain loader (terminal
  command), another's daily futures-roots sync (`src/futures/sync.rs`, curated
  `future_root`).
- Data feeds: `Product` declares `bars/trades/depth`; venue rows and order in
  `venue_source`; data plans entitlement per connection/product/venue. Capability traits
  (`BarSource`, `CloseSource`) with per-product registries already exist.
- Single user, pre-release: no compat shims; retiring the search dialog's options and
  futures steps is allowed.

## Approaches

- **A. Derivatives markets as data + provider capabilities (chosen).** Markets are
  reference rows; any connector declares what it can do for which market (list
  contracts, quote, route orders). One model for options and futures, configured where
  the user already configures market data, open to any future broker or exchange.
- B. Per-connector chain loaders configured per underlying. Simple, but a second
  configuration surface, provider-shaped, no tie to venue ordering.
- C. Fixed source per asset class. Least work, but neither flexible nor generic.

## Design (decided parts)

**Derivatives markets (reference data).** A table of derivatives markets, seeded and
extendable without code: venue code (the instrument's `venue`), label, kind (`options` |
`futures`), which underlyings it lists for (by asset class and underlying venue, e.g.
"US-listed equities and ETFs", "its own futures roots", "its own spot pairs"), the
contract identity scheme (e.g. OCC symbology for consolidated US options; the
exchange's own symbols otherwise), and contract terms defaults (multiplier, settlement,
exercise style). Seed rows for the markets the existing connectors reach; new exchanges
are new rows.

**"Can have options" is derived, not hard-coded:** an instrument shows the Options tab
when at least one options market's listing rule matches it. The same rule names which
markets to ask; whether any contracts exist is learned from the contract source when the
tab opens ("No options available for <symbol>" otherwise). No probe on every header pick.

**Provider capabilities (connector traits, next to `BarSource`/`CloseSource`):**
- `ContractSource` — list the contracts of one underlying on one market (expiries,
  strikes, rights, multiplier, the provider's own id). Declared per product as
  `Product.contracts: &[market kinds]`; registered per product like bar sources. The
  first product in the market's Data feeds order that has it supplies the chain; on
  failure the next one.
- Quotes — unchanged (`LiveQuoteFeed`, products covering the market's venue).
- `ContractRouting` (broker side) — for a market the broker can trade: map a contract's
  canonical identity to the broker's instrument (symbol and/or id), resolving lazily at
  order time when not known yet. This is how a chain listed through one provider is
  tradable through any broker that trades that market.

**Canonical identity.** Each contract is one `instrument` per market, keyed by the
market's identity scheme and deduped across sources; providers' ids go to
`broker_instrument` (routing) or a per-product listing map (quotes), never into the
identity.

**On-demand load.** `GET /instruments/{id}/derivatives` returns, per market that may list
the instrument: kind, market label, relay (first capable product), status (`ready` |
`loading` | `no_source` | `not_listed`), and expiries. Opening a tab whose status isn't
`ready` starts a load job (deduped per underlying + market); the tab follows the job.
Chains refresh daily for underlyings someone viewed or holds.

**Quotes on the grid.** Only the visible expiry's rows near the money (±10 strikes
around ATM) get live quotes: owner `view:<id>` at `Viewed` priority while the tab is
open, released with the usual grace. Others show the last mark or "—". A market with no
entitled quoting product shows "No quotes for <market>: set up a source".

**UI.** As on the artboard: tabs in the market panel, market switch, expiry chips, chain
grid, futures table, market/relay line, notices; the search dialog's options and
futures steps are replaced by the tabs (combos move to the Options tab's Strategy mode;
the header search also finds futures roots).

## Decided by the user

- Visual design: the design board artboard Trade · Options & futures, market first and
  relay second in every label.
- **Generic for any user, broker and exchange:** no provider-specific assumptions outside
  connectors; markets as data, providers as capabilities.
- **Futures tab follows the future itself:** picking a futures root (`ES`) or any of its
  contracts shows that root's months (and perpetuals where a market has them). Picking
  an index or ETF shows no futures; no root-to-underlying link. Basis vs the front month.
- **Options tab on everything that can have options;** when none are listed it says
  **"No options available for <symbol>"** (when no contract source exists, it says which
  to set up).

## Decided (Claude's calls; the user may correct)

- Optionable classes in the seed listing rules: equities, ETFs/ADRs, indices, futures
  (options on futures), crypto spot on markets that list crypto options. Options
  themselves, FX spot and bonds: no rule yet (a row can add them).
- Futures roots stay curated (`future_root`), now as data any futures market uses; the
  existing roots sync becomes one connector's `ContractSource` for futures.
- Live quotes only for the visible expiry, ±10 strikes around the money.
- Chain refresh: on demand + daily for viewed/held underlyings.
- Existing option instruments are re-keyed to their market's identity and venue by a
  migration (pre-release, no compat shims).

## First implementations (examples of the capabilities, not part of the model)

- Contract sources for the markets the current connectors reach: consolidated US
  options and CME futures via the existing IBKR connector; US options via the existing
  Alpaca loader. Routing for both brokers on the markets they trade.
- Later, same capabilities: Databento definitions as a contract source; crypto exchanges'
  options and perpetuals with their own connectors; any new broker or exchange.

## Left to the builder

- Exact trait signatures, the derivatives-market table layout and seed rows.
- Provider calls inside each connector within its pacing limits.
- How strategy mode reuses the strategy ticket and combo templates.
- Job/progress wiring for the on-demand load; grid virtualization for long chains.
