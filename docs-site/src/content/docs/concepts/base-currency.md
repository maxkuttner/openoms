---
title: Base currency
description: How the Positions page shows every amount in the portfolio's base currency, where the rates come from, and what is left out.
---

A portfolio can have a **base currency** (Admin › Portfolios). When it has one, the
Positions page shows market value, unrealized, Day P&L and realized in that currency,
and adds a **Total** row at the bottom of the list. The column headers name the
currency, for example **Market value (USD)**.

Prices stay in the instrument's own currency: **Avg cost** and **Price** show it.

## Where the rates come from

The OMS converts with a price it already has. There is no separate FX feed.

- For an amount in EUR in a USD book, it looks for an active spot instrument for the
  pair, such as `EURUSD` or `EUR/USD` priced in USD. If there is only the inverse pair,
  `USDEUR` priced in EUR, it uses 1 ÷ that price.
- The price comes from the same price ladder as the positions: the mid, the last
  trade, or the last close.
- A stablecoin is its own currency. USDT is not treated as USD: a USDT amount in a USD
  book needs a `USDTUSD` price.

Hover a converted figure to see the original amount, the rate, where the rate came
from and when it was priced.

## What is left out

An amount with no rate into the base currency shows a dash and a **!**. It is not added
to the Total, and is never shown as if it were already in the base currency. An open
position with no price is left out of the Total too. A **!** on the Total row names
every position it leaves out.

## Without a base currency

Each amount shows in the instrument's own currency, with the currency beside it, and
there is no Total row: amounts in different currencies are never added. The Total row
says **Set a base currency** instead.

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
gives the base-currency sums in `base`, with counts of what each sum leaves out, and the
sums of each currency in its own amounts in `currencies`.

Risk limits, statements, TCA and order notionals are not converted yet. They stay in
the currency of the instrument.
