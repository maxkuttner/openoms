---
title: Coinbase
description: Route crypto spot orders to Coinbase Advanced Trade, live only.
---

You can trade Coinbase spot pairs through the Advanced Trade API. The OMS routes orders
over REST, receives order updates on Coinbase's private user stream, and marks Coinbase
positions from Coinbase's public ticker.

:::caution[Live only]
Coinbase has no paper trading, so there is only a `coinbase-live` connection and
every order uses real money. Start with small orders.
:::

:::note
This integration is tested against Coinbase's documented API responses. It hasn't been
verified end to end with a real Coinbase account yet.
:::

## What it covers

| | |
|---|---|
| Order entry | REST: market and limit orders (GTC, IOC, FOK), cancel |
| Executions | Order updates from the private user stream (cancels, rejects, expiries); fills read over REST |
| Instruments | Spot products (`BTC-USD`, `ETH-EUR`, …) |
| Catalog | Admin Panel → Connectivity → Broker connections → **Instrument universe** |
| Prices | Coinbase's public ticker |

## Credentials

Coinbase uses a CDP API key. In the
[Coinbase Developer Platform](https://portal.cdp.coinbase.com/projects/api-keys), create a
secret API key for Advanced Trade with:

- the ECDSA signature algorithm (Ed25519 keys aren't supported);
- only the View and Trade permissions. Leave Transfer off. The OMS never
  needs to move money out, and **Test** refuses a key that can.

Coinbase shows the key once, as a key name and a private key. The broker connection
`coinbase-live` is created at startup. Open its credentials drawer and fill in:

| Field | What it is | Where to get it |
|---|---|---|
| API key | The key's name, `organizations/…/apiKeys/…` | Shown when you create the key |
| Private key (PEM) | The key's private key, starting `-----BEGIN EC PRIVATE KEY-----`; pasting it with `\n` escapes, as it appears in the downloaded JSON, works too | Shown once, when you create the key |

**Test** checks with Coinbase that the key works and has the right permissions. **Save**
applies it right away, with no restart. The Coinbase stream appears under
**Live execution streams** once it connects.

The user stream reports each order's total filled quantity but not the individual fills.
When that total is ahead of what the OMS has booked, the OMS reads the fills over REST.

## Loading instruments

When you save the credentials, the app offers to load Coinbase's spot products in a background
job. The **Instrument universe** column on **Broker connections** shows the job's state and has
**Load** / **Reload**. From a terminal: `oms setup sync-broker --broker coinbase`.

Coinbase products are their own instruments: `BTC-USD` on Coinbase is a different entry
from `BTCUSDT` on Binance. To trade on Coinbase, an admin grants the portfolio the
`coinbase-live` connection under **Portfolios → Venues**.

Coinbase quotes products in USD, USDC, USDT, EUR, GBP and a few other currencies, but not
CHF. Trade the pairs whose currencies you hold a balance in.

## Limits

- Spot only, with no futures or perpetuals.
- Market orders are sized in the base coin (for example 0.0001 BTC).
- The OMS holds stop and trailing-stop orders itself and sends a market order when they
  trigger. Stop-limit orders are refused.
- You can't amend an order. Cancel it and place a new one.
- Each fill is booked with Coinbase's commission for it, in the product's quote currency
  (see [Fees](/concepts/fees/)).
