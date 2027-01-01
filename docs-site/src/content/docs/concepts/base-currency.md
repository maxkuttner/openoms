---
title: Base currency
description: How the Positions page shows every amount in the portfolio's base currency, where the rates come from, and what is left out.
---

A portfolio can have a base currency, which you set under Admin › Portfolios. The
Positions page then shows market value, unrealized P&L, Day P&L and realized P&L in
that currency, and adds a **Total** row at the bottom of the list. The column
headers name the currency, for example **Market value (USD)**.

Prices stay in the instrument's own currency, so **Avg cost** and **Price** show it.

## Where the rates come from

The OMS has no separate FX feed. It converts with prices of currency pairs it
already has.

- To convert an amount in EUR in a USD book, it looks for an active spot instrument
  for the pair: `EURUSD` or `EUR/USD` priced in USD, or an IBKR cash pair `EUR`
  priced in USD. If only the inverse pair exists (`USDEUR` priced in EUR), it uses
  1 ÷ that price.
- The pair is priced the same way as a position: the mid, else the last trade, else
  the last close.
- A stablecoin counts as its own currency. USDT is not treated as USD, so a USDT
  amount in a USD book needs a `USDTUSD` price.

Hover over a converted figure to see the original amount, the rate, where the rate
came from and when it was priced.

## What is left out

An amount with no rate into the base currency shows a dash and a **!**. It is not
added to the Total, and it is never shown as if it were already in the base
currency. An open position with no price is left out of the Total too. A **!** on
the Total row names every position it leaves out.

## Without a base currency

Each amount shows in the instrument's own currency, with the currency beside it.
Nothing is totalled, because amounts in different currencies are never added. The
bottom row says **Set a base currency** (for admins) or **No base currency** in
place of the totals.

## In the API

Each money field of `GET /portfolios/{id}/positions` is an object:

```json
"market_value": {
  "amount": 11805.0,
  "currency": "EUR",
  "base": {
    "amount": 12291.37,
    "currency": "USD",
    "rate": 1.0412,
    "rate_as_of": "2026-12-24T14:02:11Z",
    "rate_source": "EURUSD · IBKR_TWS · mid"
  }
}
```

`base` is `null` without a base currency or without a rate. `GET /portfolios/{id}/totals`
returns the base-currency sums in `base`, with counts of what each sum leaves out, and
per-currency sums in each currency's own amounts in `currencies`.

Risk limits, statements, TCA and order notionals are not converted. Money risk limits
are in the base currency but count only instruments priced in it (see
[Risk limits](/trade/risk-and-kill/)).
