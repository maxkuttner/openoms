---
title: OKX
description: Route crypto spot orders to OKX, demo trading or live.
---

You can trade OKX spot pairs. The OMS routes orders to OKX over its v5 REST API, receives
fills on OKX's private WebSocket, and marks OKX positions from OKX's public tickers.

:::note
This integration is tested against OKX's documented API responses. It hasn't been
verified end to end with a real OKX account yet.
:::

## What it covers

| | |
|---|---|
| Order entry | REST: market and limit orders (GTC, IOC, FOK), cancel |
| Executions | OKX's private orders stream: fills, partial fills, cancels |
| Instruments | Spot pairs |
| Catalog | Admin Panel → Connectivity → Broker connections → **Instrument universe** |
| Prices | OKX's public tickers, for OKX pairs |

## Credentials

OKX uses an API key with a passphrase. PAPER means OKX Demo Trading: log in to
okx.com, switch to Demo Trading, and create a demo API key there (demo keys only work
in Demo Trading). For LIVE, create a key under
[API](https://www.okx.com/account/my-api) in your normal account. Give the key only the
Read and Trade permissions. **Test** fails a key that can withdraw or can't trade.

Create a broker connection with OKX as the venue. Its credentials drawer opens with
these fields:

| Field | What it is | Where to get it |
|---|---|---|
| API key | Identifies your key | Shown on the API page after you create the key |
| API secret | The key's secret | Shown once, when you create the key; if you lost it, create a new key |
| Passphrase | The passphrase you typed when creating the key | You chose it; OKX cannot show it again |

**Test** checks the key's permissions with OKX. **Save** applies the key right away, with
no restart. The OKX stream appears under **Live execution streams** once it connects.

## Loading instruments

When you save the credentials, the app offers to load OKX's spot pairs in a background job. The
**Instrument universe** column on **Broker connections** shows the job's state and has
**Load** / **Reload**. From a terminal: `oms setup sync-broker --broker okx`.

OKX pairs are their own instruments: `BTC-USDT` on OKX and `BTCUSDT` on Binance are two
entries in the instrument picker, one per venue. To trade on OKX, an admin grants the portfolio the
`okx-paper` (or `okx-live`) connection under **Portfolios → Venues**.

## Paper or live

| Variable | Values | Default |
|---|---|---|
| `OKX_ENV` | `PAPER` (Demo Trading) or `LIVE` | `PAPER` |

`OKX_ENV` picks which connection the instrument load uses. The connection itself
(`okx-paper` or `okx-live`) decides where its orders go.

## Prices

The OMS marks OKX positions from OKX's public tickers, which need no account or key.
Demo Trading positions are marked at live OKX prices.

## Limits

- Spot only, in cash mode. There's no margin, perpetuals, futures or options.
- Accounts registered in the US, EEA or Australia use separate OKX hosts, which the
  OMS doesn't support yet.
- The OMS holds stop and trailing-stop orders itself and sends a market order when they
  trigger. Stop-limit orders are refused.
- You can't amend an order. Cancel it and place a new one.
- Limit prices are sent as you enter them, and OKX rejects a price that doesn't fit the
  pair's tick size.
- Each fill is booked with the fee or rebate OKX reports for it (see [Fees](/concepts/fees/)).
