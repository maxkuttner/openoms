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

## Priority per venue

Each venue has an ordered list of products. The first one that works wins. If it goes
silent for 10 seconds, the next takes over, and the first resumes when its data returns.
You set the order on the Data feeds board (below).

## The mark ladder

The mark of a listing is the first rung that has a price:

1. The **mid** of a fresh two-sided quote: not older than 60 seconds, and the venue is open.
2. The **last trade**.
3. The **official close**, labelled with its date. A close older than 5 sessions gives
   no price.
4. **No price**, with the reason shown (for example "IBKR line limit" or "not subscribed").

Delayed data is labelled **delayed** wherever it is shown.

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
its recent closes are backfilled.

## Day P&L

Day P&L = today's quantity × (price − previous session's close).

It shows "—" while the current session's close is not stored yet, because the previous
close cannot be told apart from a stale one before then.

## The Data feeds board

**Admin → Connectivity → Data feeds** has one row per venue, with its products as chips
in priority order. A chip shows one status:

| Status | Meaning |
| --- | --- |
| live | Quotes are arriving in real time |
| delayed | Quotes arrive, but delayed |
| down | The feed is configured but not delivering |
| stopped | You stopped it |
| off | You turned the product off for this venue |
| not set up | The product needs credentials you have not entered |
| not subscribed | The provider refused the data (no subscription) |
| different market | Not the venue's own market; never used |

You can reorder the chips, and turn a product on or off. A change shows a preview of what
it does to your listings, and takes effect when you press **Save**. **Check an
instrument** shows which product prices a listing right now, and why.

Credentials for a product are entered in its own panel; see the
[Databento](/integrations/databento/) and [Interactive Brokers](/integrations/interactive-brokers/)
pages.
