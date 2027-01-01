---
title: Fees
description: How OpenOMS books the fees a venue charges on fills, and what they do to positions and P&L.
---

OpenOMS books the fee that a venue reports for a fill. It never estimates one, so
if the venue sends no fee, none is booked. Each fee is stored as its own order event
(`order_fee_charged`) with an amount and a currency, and shows in the order's event
list and the audit trail.

A charged fee is a positive amount and a rebate is negative, whatever sign
convention the venue uses.

## Three effects

What a fee does depends on how its currency relates to the instrument.

**Quote currency** (the instrument's currency). The fee reduces realized P&L. Trade
BTCUSDT and pay a 0.50 USDT fee, and realized P&L is 0.50 lower. The P&L figure from
the API is already net of these fees.

**Base asset** (crypto and FX pairs). The fee reduces the position's quantity at
average cost. Buy 1 BTC on BTCUSDT and pay a 0.001 BTC fee, and the position is
0.999 BTC, which is what the venue holds. This also applies to a short or flat
position, where the fee can leave a small residual or take the position across zero.
Average cost and realized P&L don't change, and neither does the order's filled
quantity, which records what traded.

**Any other currency.** The fee is recorded and shown as a per-currency total on the
position. It doesn't touch quantity or P&L. A 0.01 BNB fee on BTCUSDT, or a USD
commission on a CAD-quoted stock, lands here.

Fees are booked in the currency the venue charged. For a portfolio with a
[base currency](/concepts/base-currency/), the positions API also returns each of
these other-currency totals converted, where it has a rate.

## Rebates

A maker rebate books as a negative fee. In the quote currency it increases realized
P&L, in the base asset it increases the quantity, and in any other currency it lowers
that currency's total.

## Venue notes

- **Binance:** the fee and its currency come with each trade.
- **Bybit:** the currency is the one Bybit reports (`feeCurrency`). When it reports
  none, a buy is charged in the base coin and a sell in the quote coin.
- **OKX:** the fee comes with each fill. OKX reports a charge as a negative number,
  and OpenOMS flips the sign.
- **Coinbase:** the commission comes with each fill, in the product's quote currency.
- **Hyperliquid:** the fee comes with each fill, in the token Hyperliquid names
  (USDC if it names none).
- **Interactive Brokers (TWS):** the commission arrives just after the fill, so it
  is booked as a separate fee entry slightly later.
- **Interactive Brokers (FIX):** the fee is taken from the execution report when it
  carries a commission or miscellaneous fee.
- **Alpaca:** no commission is reported, so nothing is booked.

## Limits

- **No backfill.** Fills booked before OpenOMS started booking fees have none, and
  there is no job that adds them.
- **No FX in the totals.** A position with fees in several currencies shows them side
  by side.
- **Missed fills.** A fill that the reconciler recovers from the venue's fill history
  carries its fee. IBKR over FIX has no fill history to recover from, so a fill its
  session misses may not be booked at all.

## Where fees show

In the web app, the orders blotter on **Trade** has a **Fees** column: amounts per
currency joined with ` · `, and empty when there are none. The positions table has
its own **Fees** column, hidden by default, which lists only the fees in other
currencies. The API returns `fees` on each order and `other_fees` on each position.
