---
title: Order entry
description: Place and cancel orders from the cockpit's Trade page.
---

Open **Trade → Order entry**.

1. Pick the instrument with the search field (press `/`). The ticket takes it from
   there; there is no second instrument field. Star it to add it to your watchlist.
2. In the ticket, choose the **portfolio** and **venue** (only the venues the portfolio is granted; with
   one, it is preselected), **Buy** or **Sell**, the
   **quantity**, **Market** or **Limit** (with a limit price) and the time in force
   (Day, GTC, IOC, FOK).
3. Submit. The order passes the portfolio's pre-trade checks (size, notional, price
   band); a rejection shows the reason.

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

Working orders, fills and positions show below the chart. Cancel an order from the
blotter. Drag the handles to resize the chart and side column.

Placing and cancelling needs **trade** access on the portfolio and, if MFA is required,
a session that passed it. See [Sign-in and users](/configuration/login/).
