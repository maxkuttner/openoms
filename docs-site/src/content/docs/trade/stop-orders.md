---
title: Stop orders and contingencies
description: Stop, stop-limit and trailing orders, plus bracket and OCO. Native or held by the OMS.
---

Open **Advanced** in the order ticket to place these orders. The panel is closed by default.

## Order types

| Type | What it does |
|---|---|
| **Market** | Fills at once at the best price. |
| **Limit** | Fills at your limit price or better. |
| **Stop** | Waits for the stop price. Then it becomes a market order. |
| **Stop-limit** | Waits for the stop price. Then it becomes a limit order. |
| **Trailing stop** | A stop that follows the price. You set a trail by amount or by percent. |

## Native or synthetic

A **native** order is held by the venue. The venue watches the price and fires it.

A **synthetic** order is held by the OMS. The OMS watches the price and sends a
market order when the stop price is reached. Until then the venue does not know the order.

The OMS decides, per venue. You do not choose. To see which one you got:

- The blotter shows a **synthetic** tag on the order.
- A synthetic stop has the status **Armed** until it fires.
- The ticket lists an order type as "not on this venue" when the venue and the OMS cannot take it.

| Venue | Stop | Stop-limit | Trailing stop |
|---|---|---|---|
| IBKR TWS | Native | Native | Synthetic |
| Alpaca (equities) | Native | Native | Synthetic |
| Alpaca (crypto) | Not held. Use stop-limit. | Native | Synthetic |
| Binance spot | Synthetic | Native | Synthetic |
| Other venues | Synthetic | Refused | Synthetic |

Rules by venue:

- **Alpaca:** a stop order takes the time in force **Day** or **GTC** only.
  Alpaca crypto has no plain stop. Use a stop-limit.
- **Binance:** the venue holds a stop-limit only. A plain stop is synthetic.
- A venue that holds no stop-limit refuses it. The OMS does not simulate a stop-limit.

## A synthetic stop

Rules:

- A synthetic stop must be **GTC**. The OMS refuses other times in force.
- The OMS checks the order against your risk limits when you place it.
- The stop is stored in the database. It survives a restart.

### When it fires

- A **sell** stop fires when the **bid** is at or below the stop price.
- A **buy** stop fires when the **ask** is at or above the stop price.
- The price must have a bid and an ask. It must be less than 30 seconds old.
  It must also be newer than the moment the stop was armed.
  The OMS never fires on a stale or one-sided price. It waits for a fresh one.
- The OMS sends a **market order**. It can fill away from the stop price.
  In a fast market the fill can be much worse.

### Risk is checked again

The OMS checks the risk limits a second time when the stop fires.
The check uses the price at that moment.

- If the check refuses the order, the OMS **cancels** the stop.
  The cancel reason starts with `stop not sent:` and the blotter shows it.
  The OMS also raises a `STOP_NOT_SENT` alert.
- If the venue is down, the stop **stays armed**. The OMS tries again on the next pass.
- If the OMS cannot tell whether the venue got the order, it raises a
  `STOP_NOT_SENT` alert. Check the order at the venue.

## Trailing stop

A trailing stop is always synthetic. Set one of these:

- **Trail amount:** a price distance, for example 2.00.
- **Trail percent:** a percentage of the best price, more than 0 and less than 100.

For a sell, the OMS tracks the highest price. The stop sits the trail distance below it.
For a buy, the OMS tracks the lowest price. The stop sits the trail distance above it.
The stop moves with the best price. It never moves back. A fire needs a later price than the move.

## Bracket and OCO

**Bracket:** an entry order with two exits. One exit takes profit. The other cuts the loss.
Fill one exit and the other is cancelled.

**OCO** (one cancels the other): two orders. When one fills, the OMS cancels the other.

Set **Take profit** and **Stop loss** for a bracket. Use the **OCO** switch for an OCO.

Rules:

- The exits wait for the **entry to fill**. Then the OMS releases them.
  The OMS checks risk again at that moment.
- A partial fill of one exit cancels the other exit. Use exits of the **full size**,
  so a partial take-profit fill never leaves a position without a stop.
- A bracket exit must be on the other side of the entry.
  A take profit and a stop loss must lie on the correct sides of the price.
- A trailing stop cannot be a bracket entry.
- An exit is a limit or stop order. A stop exit follows the stop rules above.
  A venue with no native stop uses a synthetic stop loss.
  A bracket with a stop-limit loss is refused on a venue that holds no stop-limit.

### Native or linked

The ticket shows a badge on a bracket or an OCO.

- **Native:** the venue holds the group and cancels the partner itself.
  IBKR TWS and Alpaca hold brackets and OCO. Binance spot holds OCO.
- **Linked:** the OMS holds the group. It sends and cancels each order itself.

### Double fill

A linked pair can fill twice. The OMS cancels one order after the other fills.
In that gap, the venue can fill both orders. The OMS books both fills and raises an
`OCO_DOUBLE_FILL` alert. Check your position.

## Kill and restart

- **Kill** cancels the armed stops and every waiting leg of a bracket or an OCO.
  See [Risk limits and the kill switch](/trade/risk-and-kill/).
- A **restart** loses nothing. Armed stops are in the database. The OMS reads them at boot
  and starts watching again. It sends a released exit that never reached its venue.
- Cancel an armed stop from the blotter, as with any open order.
