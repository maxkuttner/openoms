---
title: Stop orders and contingencies
description: Stop, stop-limit and trailing orders, plus bracket and OCO, held by the venue or by the OMS.
---

To place a stop, trailing stop, bracket or OCO order, open **Advanced** in the order ticket. The panel is
closed by default.

## Order types

| Type | What it does |
|---|---|
| **Market** | Fills at once at the best price. |
| **Limit** | Fills at your limit price or better. |
| **Stop** | Waits for the stop price, then becomes a market order. |
| **Stop-limit** | Waits for the stop price, then becomes a limit order. |
| **Trailing stop** | A stop that follows the price. You set the distance as an amount or a percent. |

## Native or synthetic

A **native** stop is held by the venue, which watches the price and fires it.

A **synthetic** stop is held by the OMS. The OMS watches the price and sends a market order when the stop
price is reached. Until then the venue doesn't know about the order.

Which one you get depends on the venue. You don't choose. The order ticket shows it, and an order type
that neither the venue nor the OMS can take is marked "(not on this venue)". In the blotter, a synthetic
stop has a **synthetic** tag and the status **Armed** until it fires.

| Venue | Stop | Stop-limit | Trailing stop |
|---|---|---|---|
| IBKR TWS | Native | Native | Synthetic |
| Alpaca (equities) | Native | Native | Synthetic |
| Alpaca (crypto) | Rejected. Use stop-limit. | Native | Synthetic |
| Hyperliquid | Native | Native | Synthetic |
| Binance spot | Synthetic | Native | Synthetic |
| Other venues | Synthetic | Refused | Synthetic |

A few venues have extra rules:

- Alpaca stops must have the time in force **Day** or **GTC**. Alpaca rejects a plain stop for crypto, so
  use a stop-limit there.
- Binance holds stop-limits only, so a plain stop is synthetic.
- The OMS doesn't simulate stop-limits. A venue that can't hold one refuses it.

## A synthetic stop

A synthetic stop must be **GTC**, and the OMS refuses any other time in force. Option orders must be
**Day**, so you can't place a synthetic stop, including a trailing stop, on an option.

The OMS checks the order against your risk limits when you place it. The stop is stored in the database,
so it survives a restart.

### When it fires

A **sell** stop fires when the **bid** is at or below the stop price. A **buy** stop fires when the
**ask** is at or above it.

The quote needs both a bid and an ask, must be no more than 30 seconds old and must be newer than the
moment the stop was armed. The OMS waits for a usable quote and never fires on a stale or one-sided one.

When the stop fires, the OMS sends a **market order**. It can fill away from the stop price, and in a fast
market much worse.

### Risk is checked again

When the stop fires, the OMS runs the risk and compliance checks again at the current price.

- If a check refuses the order, the OMS **cancels** the stop. The cancel reason shows in the blotter and
  starts with `stop not sent:`, or with `compliance:` for a compliance refusal. The OMS also raises a
  `STOP_NOT_SENT` alert.
- A stop is also cancelled if the instrument can no longer be traded at the venue.
- If the broker isn't connected, the stop **stays armed** and the OMS tries again.
- If the OMS can't tell whether the venue got the order, it raises a `STOP_NOT_SENT` alert. Check the
  order at the venue.

## Trailing stop

A trailing stop is always synthetic. Set one of these:

- **Trail amount:** a price distance, for example 2.00.
- **Trail percent:** a percentage of the best price, more than 0 and less than 100.

For a sell, the OMS tracks the highest bid and keeps the stop the trail distance below it. For a buy, it
tracks the lowest ask and keeps the stop the same distance above. The stop only moves in your favour,
never back. A quote that moves the stop can't also fire it.

## Bracket and OCO

A **bracket** is an entry order with two exits, one to take profit and one to cut the loss. When one exit
fills, the other is cancelled.

An **OCO** (one cancels the other) is a pair of orders. When one fills, the OMS cancels the other. Both
must be in the same portfolio and instrument.

Set **Take profit** and **Stop loss** for a bracket, or use the **OCO** switch for an OCO.

### Bracket rules

- In a linked bracket (see below), the exits wait until the **entry is done**. That means filled, or
  cancelled or expired after a partial fill. **A partially filled entry has no stop loss until then.**
  The exits are sized to the filled quantity. If nothing filled, they're cancelled.
- The OMS checks risk again when it releases the exits. If it refuses one, it cancels it with a reason
  starting `exit not sent:` and raises a `STOP_NOT_SENT` alert.
- Both exits are on the opposite side of the entry and are GTC. The take profit and stop loss must be on
  the correct sides of the entry price.
- The take profit is a limit order. The stop loss is a stop, or a stop-limit if you use the API. The
  stop rules above apply to it, so a venue with no native stop gets a synthetic stop loss.
- A bracket with a stop-limit loss is refused on a venue that can't hold a stop-limit.
- A trailing stop can't be a bracket entry.

:::caution
In a linked pair, any fill of one order, even a partial one, cancels the other order completely. After a
partial take-profit fill, the rest of the position has no stop.
:::

### Native or linked

The ticket shows a badge on a bracket or OCO:

- **Native:** the venue holds the group and cancels the partner itself. IBKR TWS and Alpaca can hold
  brackets and OCOs. Binance spot can hold OCOs.
- **Linked:** the OMS holds the group and sends and cancels each order itself.

The badge reflects what the venue supports. A particular group can still end up linked. A native bracket
needs a market or limit entry and a stop loss the venue can hold. A native OCO needs one limit order and
one stop or stop-limit, with the same side, quantity and account, both held by the venue. On Binance that
means the stop has to be a stop-limit. A native bracket's exits are live at the venue from the first fill.

### Double fill

A linked pair can fill twice. The OMS cancels the second order only after the first one fills, and the
venue can fill both in between. The OMS books both fills and raises an `OCO_DOUBLE_FILL` alert. Check your
position.

## Kill and restart

A [kill](/trade/risk-and-kill/) cancels armed stops and every waiting leg of a bracket or OCO.

A restart loses nothing. The OMS reads armed stops from the database at boot and starts watching them
again. It also sends any released exit that never reached its venue.

To cancel an armed stop, cancel it from the blotter like any open order.
