---
title: Hyperliquid
description: Trade Hyperliquid perpetuals, testnet or live, with funding booked to your positions.
---

You can trade Hyperliquid perpetuals, which settle in USDC. The OMS signs orders with a
Hyperliquid API wallet, receives order updates, fills and funding payments over
Hyperliquid's WebSocket, and marks positions from Hyperliquid's public best bid and offer.

:::note
This integration is tested against Hyperliquid's documented API and its SDK's signatures.
It has not yet been verified end to end with a real Hyperliquid account.
:::

## What it covers

| | |
|---|---|
| Order entry | Market, limit (GTC, IOC), stop and stop-limit orders; cancel |
| Executions | Order updates, fills (liquidations included) and funding payments |
| Instruments | The perpetuals of Hyperliquid's main perp dex, e.g. `BTC-PERP` |
| Catalog | Admin Panel → Connectivity → Broker connections → **Instrument universe** |
| Prices | Hyperliquid's public best bid and offer, for Hyperliquid perpetuals |

## Credentials

Hyperliquid has no API keys. Instead, an API wallet signs orders for your account. It can
trade but it can't withdraw. Create one at [app.hyperliquid.xyz/API](https://app.hyperliquid.xyz/API)
(for PAPER, use [the testnet](https://app.hyperliquid-testnet.xyz/API)), approve it, and copy
its private key. The key is shown only once.

Create a broker connection with Hyperliquid as the venue. Its credentials drawer has these fields:

| Field | What it is | Where to get it |
|---|---|---|
| Account address | Your account's 0x address: the wallet that holds the USDC | Your wallet, or the top right of app.hyperliquid.xyz |
| API wallet private key | The key that signs orders | Shown once, when you create the API wallet |

The account address isn't secret, because Hyperliquid's account data is public by address.
**Test** checks that the API wallet is approved for that account. **Save** applies the
credentials right away, with no restart. The Hyperliquid stream appears under
**Live execution streams** once it connects.

For a sub-account, enter the sub-account's address and an API wallet approved for it.

## Loading instruments

When you save the credentials, the app offers to load Hyperliquid's perpetuals in a background job. The
**Instrument universe** column on **Broker connections** shows the job's state and has
**Load** / **Reload**. From a terminal: `oms setup sync-broker --broker hyperliquid`.

Each coin is one instrument, `<COIN>-PERP` on venue Hyperliquid, priced in USDC. To trade on
Hyperliquid, an admin grants the portfolio the `hyperliquid-paper` (or `hyperliquid-live`)
connection under **Portfolios → Venues**.

## Paper or live

| Variable | Values | Default |
|---|---|---|
| `HYPERLIQUID_ENV` | `PAPER` (testnet) or `LIVE` | `PAPER` |

`HYPERLIQUID_ENV` picks which connection the instrument load uses. The connection itself
(`hyperliquid-paper` or `hyperliquid-live`) decides where its orders go.

## Orders

- A market order goes out as an immediate-or-cancel limit 5% through the mid price, as on
  Hyperliquid's own app. Whatever the book can't fill at that price is cancelled.
- A limit price is rounded to what Hyperliquid accepts: at most 5 significant figures and
  6 minus the coin's size decimals after the point (whole-number prices always pass).
  A buy rounds down and a sell rounds up, so you never get a worse price than you asked for.
  Quantities are rounded to the coin's size step.
- Stop and stop-limit orders are Hyperliquid stop-loss triggers. A stop triggers a
  market order, and a stop-limit triggers a limit order at your price.
- A reduce-only order, of any type, can only shrink the account's position on Hyperliquid.
- A post-only order is a limit order (GTC or Day) that Hyperliquid cancels if it would fill
  at once (Hyperliquid calls this add-liquidity-only).
- Reduce-only and post-only work on single orders, not on algo or block orders.
- Hyperliquid refuses orders worth less than 10 USDC.

Reduce-only applies to the whole Hyperliquid account. When several portfolios share the
account, an order that reduces one portfolio's position could still open or enlarge the
account's position, and Hyperliquid then refuses it.

## Margin

When the venue is Hyperliquid, the order ticket shows the account's margin in USDC: account value,
available, margin used and maintenance margin. For the chosen perpetual it also shows the leverage,
the margin mode (cross or isolated), the largest buy and sell the free margin allows, and the
account's position with its liquidation price.

Before it sends an order, the OMS asks Hyperliquid how much of that perpetual the account can
buy or sell. A larger order is refused with `insufficient_margin` and stays on record as a risk
rejection. Reduce-only orders, **Flatten** orders, algo parent orders and trailing stops (which the
OMS holds itself) skip this check. If Hyperliquid doesn't answer within 2 seconds or returns an
error, the order goes ahead and Hyperliquid checks the margin itself.

The API is `GET /portfolios/{id}/margin?account_id=…&instrument_id=…`.

## Funding

Hyperliquid settles funding every hour. The OMS books each payment, paid or received, once and
splits it across the portfolios that held the perpetual through this account at that moment, in
proportion to their positions. Like a fee, a payment changes the position's realized P&L. If no
portfolio held the position, the payment goes to the connection's default portfolio. Without a
default portfolio, it's recorded but not assigned to any portfolio.

Payments arrive on the stream. The reconciler also reads them again, starting an hour before the
newest one booked, and books any that were missed.

## Prices

The OMS marks Hyperliquid positions from the public best bid and offer on mainnet, which needs
no account or key. Testnet positions are marked at mainnet prices too.

## Limits

- Only perpetuals of the main perp dex are loaded, not spot pairs or HIP-3 dexes.
- You set leverage and margin mode on Hyperliquid. The OMS shows them but can't change them.
- There are no take-profit triggers and no fill-or-kill (Hyperliquid has none).
- Bracket and OCO exit legs aren't sent as reduce-only.
- A liquidation arrives as fills of an order the OMS didn't place. Reconciliation handles it
  like any other outside order (see [Reconciliation](/concepts/reconciliation/)).
- Fees are booked per fill, in the token Hyperliquid charges (see [Fees](/concepts/fees/)).
