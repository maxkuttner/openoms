---
title: Bybit
description: Route crypto spot orders to Bybit, testnet or live.
---

Use this connection to trade crypto spot pairs on Bybit. The OMS sends orders over
Bybit's v5 REST API, receives fills on Bybit's private WebSocket and prices Bybit
positions from Bybit's public order book.

:::note
This integration is tested against Bybit's documented API responses, but has not yet
been verified end to end with a real Bybit account.
:::

## What it covers

| | |
|---|---|
| Order entry | REST: market and limit orders (GTC, IOC, FOK), cancel |
| Executions | Bybit's private order and execution stream: fills, partial fills, cancels, rejects |
| Instruments | Spot pairs |
| Catalog | Admin Panel → Connectivity → Broker connections → **Instrument universe** |
| Prices | Bybit's public spot book, for Bybit pairs only |

## Credentials

Bybit uses an **HMAC API key**. For PAPER, sign up at the
[Bybit testnet](https://testnet.bybit.com/) and open
[API management](https://testnet.bybit.com/app/user/api-management); for LIVE, use
[API management](https://www.bybit.com/app/user/api-management) on bybit.com. Create a
**System-generated** key with **Read-Write** permission for spot trading.

Create a broker connection with **Bybit** as the venue; its credentials drawer opens
with these fields:

| Field | What it is | Where to get it |
|---|---|---|
| API key | Identifies your key | Shown in API management after you create the key |
| API secret | The key's secret | Shown once, when you create the key; if you lost it, create a new key |

**Test** checks the key against Bybit. **Save** applies it right away, without a restart,
and the Bybit stream appears under **Live execution streams** once it connects.

## Loading instruments

Saving the credentials offers to load Bybit's spot pairs as a background job. The
**Instrument universe** column on **Broker connections** shows its state and has
**Load** / **Reload**. From a terminal, run `oms setup sync-broker --broker bybit`.

Bybit pairs are their own instruments: `BTCUSDT` on Bybit and `BTCUSDT` on Binance are
two entries in the instrument picker, one per venue. Before a portfolio can trade on
Bybit, an admin has to grant it the `bybit-paper` (or `bybit-live`) connection under
**Portfolios → Venues**.

## Paper or live

| Variable | Values | Default |
|---|---|---|
| `BYBIT_ENV` | `PAPER` (testnet) or `LIVE` | `PAPER` |

`BYBIT_ENV` chooses the Bybit connection that the OMS creates at startup and loads
instruments through. The connection itself (`bybit-paper` or `bybit-live`) decides where
its orders go.

## Prices

The OMS subscribes to Bybit's public spot top of book, which needs no account or key. The
feed always comes from Bybit's production market, including for positions held on testnet.
A Bybit listing is priced from Bybit's feed only, and Bybit's book never prices a Binance
pair.

## Limits

- The connection trades spot only, without perpetuals, futures, options or margin.
- There is no FIX connection. Bybit offers FIX to institutional clients only.
- Orders cannot be amended. Cancel the order and place a new one.
- A `day` limit order is sent as GTC, because Bybit trades around the clock.
- The OMS books the fee Bybit reports on each execution. See [Fees](/concepts/fees/).
