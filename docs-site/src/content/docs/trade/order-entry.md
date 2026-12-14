---
title: Order entry
description: Place and cancel orders from the cockpit's Trade page.
---

Open **Trade → Order entry**.

1. Pick the instrument with the search field (press `/`). The ticket takes it from
   there; there is no second instrument field. Star it to add it to your watchlist.
   Typing a futures root (`ES`, or part of its name) also offers the root: picking it
   picks its front-month contract.
2. In the ticket, choose the **portfolio** and **venue** (only the venues the portfolio is granted; with
   one, it is preselected), **Buy** or **Sell**, the
   **quantity**, **Market** or **Limit** (with a limit price) and the time in force
   (Day, GTC, IOC, FOK). Open **Advanced** for stop, stop-limit and trailing orders,
   and for bracket and OCO. See [Stop orders and contingencies](/trade/stop-orders/).
   To work a large order over a window, use the **Algo** section: see [Execution algorithms](/trade/algos/).
   On a venue that takes them (Hyperliquid), the ticket offers **Reduce-only** and
   **Post-only** for a single order. Post-only needs a limit order, GTC or Day.
3. Submit. The order passes the portfolio's pre-trade checks (size, notional, price
   band); a rejection shows the reason. On a margin venue the ticket shows the account's
   margin, and an order larger than the free margin allows is refused before it is sent
   (unless it is reduce-only).

A portfolio with no granted venue cannot trade; ask an admin to
[grant one](/configuration/login/#grants).

## Chart, order book and trades

Pick an instrument and the Trade page shows its **chart**, **Order Book** and **Trades**,
all from the products that relay that listing's own venue, in the order set on the
[Data feeds board](/concepts/market-data/#the-data-feeds-board). A listing with no source
shows "No market data for this listing: set up a source", linking to Data feeds.

**Chart.** Candles with volume. The size tabs are `1m 5m 15m 1h 4h 1D`; the **More** menu
adds `3m 30m 2h 8h 12h 3D 1W 1M`. The chart loads 500 bars and loads 500 more when you
scroll to the left edge, keeping your place. The newest candle moves with the live feed.
Toggle **MA(20)**, **EMA(20)** and **VWAP**: they are computed in your browser from the
bars on screen. VWAP starts afresh at each session open of the listing's venue (in the
venue's own time zone, so CME's 17:00 Chicago open counts); a venue open 24/7, or one
without a calendar, restarts it at 00:00 UTC. Hover a bar to see its
**origin** (`venue`: the venue's own bar; `built`: built from trades) and the product that
supplied it. Your open limit orders are drawn as dashed lines (`BUY 2 @ 100`) and your
position's average entry as a solid line (`Entry 4`; one line per portfolio when some are
long and others short); the lines only display, you cannot
drag them. "No bar history from this source" means the source offers no stored bars.

**Order Book** shows up to 20 levels per side, grouped by tick-size multiples you pick.
A source with only the best bid and ask says "top of book only". **Trades** lists the last
50 fills, newest first, and is not stored; a source without a trade stream says "No trades
from this source". Data from a delayed product is labelled "Delayed".

## Options and Futures tabs

Next to **Chart**, the Trade page shows an **Options** tab when a derivatives market lists
options on the picked instrument (a stock, an ETF, an index, a future), and a **Futures**
tab when the pick is a futures contract. Opening a tab loads that market's contracts the
first time; until then nothing is asked of any source. When several markets list them,
buttons at the top switch between markets.

Each tab names where its data comes from, market first and the relay second:
"US listed options — via IBKR (TWS) · Delayed", or "&lt;market&gt; — direct" when the market
relays itself. A tab can also say:

- "No options available for &lt;symbol&gt;": the market lists none.
- "No contract source for &lt;market&gt;: set up a source": no product on the
  [Data feeds board](/concepts/market-data/#derivatives-markets-and-contract-sources) lists the market's contracts.
- "No quotes for &lt;market&gt;: set up a source": contracts are listed, but nothing quotes them.
- "Could not load contracts from &lt;market&gt;", with **Retry**.

**Options.** The expiry buttons are **Next**, **1W**, **1M**, **3M** and **6M**, with a
date picker for other dates. A status line above the chain says if prices are live,
delayed, refused or not there yet; see
[Getting option prices from IBKR](/integrations/interactive-brokers/#getting-option-prices-from-ibkr).
Pick an expiry (and, where a symbol has several, such as SPX and SPXW, the
option root). The chain shows calls and puts side by side around the strike, the
at-the-money strike marked **ATM** and the in-the-money side shaded. The ten strikes either
side of the money get live quotes; the others show their last mark, greyed.

- **Single:** click an ask to buy or a bid to sell. The contract goes on the ticket; a live
  price starts a limit order at that price, a greyed one sets no price.
- **Strategy:** each click adds a leg (ask buys, bid sells; click again to remove it). The
  footer shows the legs and the net debit or credit; **Open strategy ticket** sends the
  legs to the strategy ticket.

**Futures.** One row per contract of the root on that market: contract, expiry, bid, ask,
last and **basis**, the contract's price (its last, else its mark) minus the front
month's. The front month is the dated contract that expires next; expired contracts are
not shown. Click an ask to buy or a bid to sell (a live price sets the limit), or the
contract to put it on the ticket as it is.

While a contract is on the ticket, the header, chart and book stay on your pick.
**← back to &lt;symbol&gt;** puts the ticket back as it was before the first contract.

Working orders, fills and positions show below the chart. Cancel an order from the
blotter. Drag the handles to resize the chart and side column.

Placing and cancelling needs **trade** access on the portfolio and, if MFA is required,
a session that passed it. See [Sign-in and users](/configuration/login/).
