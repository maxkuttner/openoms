---
title: Market data, marks and closes
description: How the OMS picks a price for each listing, what the mark ladder shows, and how Day P&L uses official closes.
---

## One venue, one price

A listing is an instrument on a venue (`symbol@venue`). It is priced only from data
of **its own venue**. Another exchange's price is never used, even when the instrument
trades there too: a US stock listed on two exchanges has two listings, each with its own
mark.

Each venue has one or more **data products**: the provider's product for that venue.
Examples are an IBKR market-data subscription, a Databento dataset, or the exchange's
own public feed. The crypto exchanges (Binance, Bybit, OKX, Coinbase) are priced from
their own feed only.

Alpaca's free IEX feed is a different market from the exchange you trade on. The OMS
never uses it for a mark; the board shows it as **different market**.

## Bars, the book and trades

What a source offers differs, and the Trade page says so rather than filling gaps:

| Source | Bars | Trades | Book |
| --- | --- | --- | --- |
| Binance | stored | yes | 20 levels |
| IBKR (TWS) | stored | yes | top of book only |
| Databento OPRA | stored | yes | top of book only |
| Bybit, OKX, Coinbase | none | none | top of book only |

Bars of a source that stores them are kept by the OMS: **1m** for 30 days, **1h** for a
year and **1D** indefinitely. Other sizes are built from these: 3m, 5m, 15m and 30m from
1m; 2h, 4h, 8h and 12h from 1h; 3D, 1W and 1M from 1D. Nothing is shown below 1m. 1m and
1h bars align to UTC; 1D bars to the venue's session date; weeks start on Monday and months
on the 1st. A bar is either a **venue** bar (the venue's own) or a **built** one (made from
the trade stream); a venue bar replaces a built one, never the reverse, and each bar keeps
the product it came from. A source with only quote updates and no trade stream shows live
candles built from the last price, but they are never stored.

Daily bars are for the chart only. The official close below stays the figure Day P&L uses.

## Data plans

Each broker connection has a **data plan**: what market data its account is entitled to.
The OMS learns it one of three ways, shown on the Data feeds board next to the product:

- **Detected**: the connection asks the broker (Alpaca, when you save or **Test** its
  credential, press **Re-check**, at startup and daily).
- **Observed**: learned from the quotes the connection receives (IBKR).
- **Set manually**: you pick the plan in the connection drawer's **Data plan** section.

The default setting is **Auto (detect)**, for connectors that can detect their plan.
Choose a plan by hand to override it, for example when detection is unavailable.

A plan changes how a product is shown, for instance a product that only gives another
market's prices is marked **different market**. It never changes the order you set for
the venue.

## Priority per venue

Each venue has an ordered list of products. The first one that works wins. If it goes
silent for 10 seconds **and its stream is no longer live**, the next takes over, and the
first resumes when its data returns. A quiet book on a live stream (an illiquid listing
that simply isn't trading) keeps its product: the OMS does not flap to a backup just
because nothing happened. You set the order on the Data feeds board (below).

A venue that appears after the OMS started (an instrument import, a universe load) gets
its default product order within a minute.

## The mark ladder

The mark of a listing is the first rung that has a price:

1. The **mid** of a fresh two-sided quote while the venue is open.
2. The **last trade**, under the same rule: fresh, and the venue open.
3. The **official close**, labelled with its date. A close older than 5 sessions gives
   no price.
4. **No price**, with the reason shown (for example "IBKR line limit", "not subscribed",
   "no data source set up" or "no IBKR contract (conId) for this listing").

A quote is **fresh** when it is at most 60 seconds old, or when its product's stream has
been live (heartbeat fresh) without a break since the quote arrived, and the quote is from
the current session. So a quiet book during trading hours keeps its mid or last; a dead
stream falls to the close after 60 seconds; and at the open, yesterday's last quote is not
shown as current. For IBKR, a broken market data farm (IBKR message 2103) counts as a
stream that is not live, until IBKR reports the farm OK again.

**At close.** After the venue closes, until the official close of that session is
stored, the listing is priced at the session's last quote, labelled **at close** (its mid
when two-sided). Only a quote from that session counts: from its open up to ten minutes
after its close, which takes in closing auctions such as London's and Xetra's. A later
after-hours quote does not replace it. The quote must have been fresh at the bell. Once
the official close is stored, it takes over. A quote from another session is never used.

Delayed data is labelled **delayed** wherever it is shown.

### Venue calendars

Open and close times come from each venue's calendar: US equities and options 09:30–16:00
New York, CME Globex 17:00–16:00 Chicago, Xetra and SIX 09:00–17:30 local, Eurex
08:00–22:00 Berlin, London 08:00–16:30 London. A venue without a calendar, such as the
crypto exchanges or another IBKR venue not listed here, is treated as open 24/7 with
sessions that end at 00:00 UTC.

## Official closes

The close is the figure the venue itself publishes:

| Listing | Close |
| --- | --- |
| Futures | Settlement price |
| Stocks, ETFs | Official close |
| Options | Official close; from Databento, the last trade of the day (`ohlcv-1d`) |
| Crypto | The 00:00 UTC daily candle |

The OMS fetches each venue's closes about 15 minutes after its session closes (crypto at
00:05 UTC) and retries every 10 minutes until they arrive. When you first hold a listing,
its recent closes are backfilled: the last session's, and while the venue is closed the
one before it too, so Day P&L shows from the start (on a Saturday, Friday against
Thursday).

Alpaca has no close source. A stock held only through Alpaca, with no IBKR connection
for its venue, has no previous close and so no Day P&L.

## Day P&L

Day P&L = today's quantity × (price − previous session's close).

After the bell, an **at close** price is compared with the previous session's close as
usual. A position valued at a close that is not newer than the previous session's (its
own session's close not stored yet) shows "—": the difference would not be a day's change.
Totals show "—", never 0.00, when no open position has Day P&L.

## The Data feeds board

**Admin → Connectivity → Data feeds** has one row per venue. The row shows the sources the
venue uses, as chips in priority order; the first that works prices the venue. A chip shows
one status:

| Status | Meaning |
| --- | --- |
| live | Quotes are arriving in real time |
| delayed | Quotes arrive, but delayed |
| down | The feed is connecting, or not delivering; it retries on its own |
| stopped | It won't retry until you change its configuration or credentials |
| off | A public feed that is not running |
| not set up | The product needs credentials you have not entered |
| not subscribed | The provider refused the data (no subscription) |
| different market | Not the venue's own market; never used |

- **Reorder:** drag a chip by its handle (or focus the handle and use the arrow keys).
- **Remove:** **×** takes a source off the venue; it goes back to the picker.
- **Add:** **+ Add source** lists the venue's other sources in three groups: **Ready** (can
  be added; new ones are marked), **Listed only** (no feed for it in this OMS version yet,
  such as most Databento datasets) and **Different market** (never used for prices). Only
  Ready sources can be added.

A change shows a preview of what it does to your listings, and takes effect when you press
**Save**. **Check an
instrument** shows which product prices a listing right now, and why.

Credentials for a product are entered in its own panel; see the
[Databento](/integrations/databento/) and [Interactive Brokers](/integrations/interactive-brokers/)
pages.
