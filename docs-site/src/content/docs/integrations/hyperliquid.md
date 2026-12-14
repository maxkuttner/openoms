---
title: Hyperliquid
description: Trade Hyperliquid perpetuals, testnet or live, with funding booked to your positions.
---

Hyperliquid perpetuals, settled in USDC. The OMS signs orders with a Hyperliquid
**API wallet** and receives order updates, fills and funding payments on Hyperliquid's
WebSocket. It marks positions from Hyperliquid's public best bid and offer.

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

Hyperliquid has no API keys. An **API wallet** signs orders for your account instead. It can
trade but it cannot withdraw. Create one at [app.hyperliquid.xyz/API](https://app.hyperliquid.xyz/API)
(for PAPER, use [the testnet](https://app.hyperliquid-testnet.xyz/API)). Approve it, and copy
its private key: it is shown once.

Create a broker connection with **Hyperliquid** as the venue. Its credentials drawer has these fields:

| Field | What it is | Where to get it |
|---|---|---|
| Account address | Your account's 0x address: the wallet that holds the USDC | Your wallet, or the top right of app.hyperliquid.xyz |
| API wallet private key | The key that signs orders | Shown once, when you create the API wallet |

The account address is not secret: Hyperliquid's account data is public by address.
**Test** checks that the API wallet is approved for that account. **Save** applies the
credentials right away, with no restart. The Hyperliquid stream appears under
**Live execution streams** once it connects.

For a sub-account, enter the sub-account's address and an API wallet approved for it.

## Loading instruments

Saving the credentials offers to load Hyperliquid's perpetuals as a background job. The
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

- A **market** order is an immediate-or-cancel limit 5% through the mid price, as on
  Hyperliquid's own app. What the book cannot fill at that price is cancelled.
- A **limit** price is rounded to what Hyperliquid accepts: at most 5 significant figures.
  A buy rounds down and a sell rounds up, so the price never gets worse.
  Quantities are rounded to the coin's size step.
- A **stop** or **stop-limit** order is a Hyperliquid stop-loss trigger. A stop triggers a
  market order; a stop-limit triggers a limit at your price.
- **Reduce-only**: the order can only shrink the account's position on Hyperliquid. Any type.
- **Post-only**: a limit order (GTC or Day) that Hyperliquid cancels rather than let it fill at
  once (Hyperliquid's add-liquidity-only).
- Hyperliquid refuses orders worth less than 10 USDC.

Reduce-only applies to the whole Hyperliquid account. If several portfolios share the account,
an order that reduces one portfolio can still open a position on Hyperliquid, and then
Hyperliquid refuses it.

## Margin

When the venue is Hyperliquid, the ticket shows the account's margin in USDC: account value,
available, margin used and maintenance margin. For the chosen perpetual it shows the leverage and
margin mode (cross or isolated), the largest buy and sell the free margin allows, and the
account's position with its liquidation price.

Before an order is sent, the OMS asks Hyperliquid how much the account can buy or sell of that
perpetual. A larger order is refused with `insufficient_margin` and stays on record as a risk
rejection. A reduce-only order skips the check. If Hyperliquid does not answer within 2 seconds,
the order goes on and Hyperliquid checks the margin itself.

The API is `GET /portfolios/{id}/margin?account_id=…&instrument_id=…`.

## Funding

Hyperliquid settles funding every hour. Each payment the account pays or receives is booked
once, to the portfolios holding the perpetual at that moment, in proportion to their
positions. A payment changes the position's realized P&L, like a fee. If the OMS holds no
position in that perpetual, the payment goes to the connection's default portfolio.
The stream delivers each payment; the reconciler re-reads the last hours and fills any gap.

## Prices

The OMS subscribes to Hyperliquid's public best bid and offer on mainnet (no account, no key).
It uses them to mark Hyperliquid positions. Testnet positions are marked at mainnet prices.

## Limits

- Perpetuals of the main perp dex only. Spot pairs and HIP-3 dexes are not loaded.
- Leverage and margin mode are set on Hyperliquid; the OMS shows them but does not change them.
- No take-profit triggers, and no fill-or-kill (Hyperliquid has none).
- Bracket and OCO exit legs are not sent reduce-only.
- A liquidation arrives as fills of an order the OMS did not place. Reconciliation handles it
  like any other outside order; see [Reconciliation](/concepts/reconciliation/).
- Fees: booked per fill, in the token Hyperliquid charges; see [Fees](/concepts/fees/).
