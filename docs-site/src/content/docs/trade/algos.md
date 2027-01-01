---
title: Execution algorithms
description: Work a large order over a window with TWAP, VWAP or POV. Slices, checks, end of window, cancel and kill.
---

An **execution algorithm** (algo) works one large order over a time window. It cuts the order
into small child orders, which limits the order's impact on the market.

| Algo | What it does |
|---|---|
| **TWAP** | Equal slices over time. To buy 10,000 over 2 hours, it sends about 1/120 of the order each minute. |
| **VWAP** | Slices that follow the usual volume of the day: more at busy times, less at quiet times. |
| **POV** | A share of the market volume, for example 10 percent. It trades more when the market is busy. |

## How a parent and its children work

The order you place is the **parent**. The OMS keeps it to itself: it has no venue order and
holds no position. The OMS sends the **children**, which are normal limit orders, and their fills
book the position. The parent shows the total fill, the average price and the progress.

Each child is a limit order at the touch: the ask for a buy, the bid for a sell. The OMS needs a
two-sided quote no older than 10 seconds to price it. If the parent has a limit, the child price
never goes beyond it. While the touch is outside the limit, the OMS sends nothing and waits.

When the next slice is due and has a price, the OMS cancels the previous child, and whatever it
didn't fill goes into the new one. Each slice gets one child order. A restart or a second
scheduler pass doesn't create another.

## Place an algo order

In the order ticket, open **Advanced** and choose an **Algo**. Set the end of the window.
The start is optional; empty means now. Only market and limit orders can use an algo, and an
algo order can't also be a block order. The time in force is GTC.

You can also send the `algo` field in `POST /orders/submit`:

```json
{
  "order_id": "<new UUID>",
  "client_order_id": "algo-0001",
  "portfolio_id": "<portfolio>",
  "symbol": "AAPL",
  "venue": "IBKR",
  "side": "buy",
  "order_type": "limit",
  "time_in_force": "gtc",
  "limit_price": 191.0,
  "quantity": 10000,
  "algo": {
    "kind": "twap",
    "end_at": "2026-12-09T16:00:00Z",
    "slice_secs": 60,
    "complete_at_end": false
  }
}
```

| Field | Meaning |
|---|---|
| `kind` | `twap`, `vwap` or `pov`. |
| `start_at` | Start of the window. Omit it to start now. |
| `end_at` | End of the window. |
| `participation` | POV only. A share of market volume: 0.1 is 10 percent. Refused for the other kinds. |
| `slice_secs` | Seconds between slices. |
| `complete_at_end` | Send the rest at the end of the window. Default `false`. |

### Limits

- The window is at most **24 hours**.
- The window must hold at least **2 slices**.
- The slice interval is **60 seconds** by default and at least **10 seconds**.
- POV participation must be above 0 and at most **50 percent**.
- The end of the window must be in the future.

The ticket shows "About N slices over <time>" for the window you set. The OMS refuses a request
that breaks a limit with `422` and a reason, and writes nothing.

## The slice rule

At each slice the OMS computes the **target**, the quantity that should be done by now.
The new slice is the target minus what is filled and what is still working.

This is the **catch-up rule**: a slice that didn't fill, or wasn't sent, is added to the next one.
The OMS rounds a slice down to the instrument's lot size and sends nothing below one lot.
If less than one lot is left, the algo ends.

## VWAP curve

The VWAP target follows a **volume curve**: the share of the day's volume in each 5-minute bucket.

The OMS builds the curve from the stored one-minute bars of the last **20 sessions**, taking the
**median** share for each bucket. A session with no minute volume uses its hourly bars instead.
A session that has minute bars for less than 80 % of its minutes doesn't count. With fewer than
**5 usable sessions**, the OMS uses the **built-in curve**. That curve is an approximation:
U-shaped (heavy at the open and the close) for an exchange, and flat for a venue that trades 24/7.
The order's detail view says which curve the algo uses.

For an instrument with trading sessions, the VWAP window must stay **inside one session**.
The OMS refuses a window that ends after the session. A 24/7 venue has no such limit.

## POV

POV needs volume data. The target is your share of the volume traded since the start.

- The OMS counts the 1-minute bars that it **built** itself, plus the bar of the current minute.
  It never counts bars that it took from a venue history backfill.
- At placement, the OMS refuses a POV order if the instrument had **no volume in the last 7 days**.
- If there is **no volume for 5 minutes** while the algo runs, the algo **stalls** and raises an
  `ALGO_STALLED` alert. The target stops growing until volume returns. The algo can still send
  what it already owes against the earlier volume.
- A **spike cap** limits a slice to twice the participation times the volume of the last full
  minute, so that one big print can't make a big slice. If there is no bar from the last
  3 minutes, no cap applies.

## Checks

The OMS checks the **parent for its full size** at placement, against
[risk limits](/trade/risk-and-kill/) and [compliance](/trade/compliance/).
The parent counts in full in the working exposure until its children fill.

The parent can be **held for approval**, and the algo starts when someone approves it.
If the start has already passed by then, the window moves: it starts now and keeps its length.
The **arrival price is reset at approval**.

Each **child** is checked again when it is sent, against hard limits and the halt and kill state.
A child is **never held** for approval. **3 refusals in a row** stop the algo: the OMS cancels the
children and the parent and raises an `ALGO_STALLED` alert with the last reason.

A halted portfolio sends nothing. The algo waits, and the window doesn't move.

## Arrival price and slippage

The **arrival price** is the mid price when the OMS accepts the order. It needs a fresh price,
no older than 30 seconds. Without a two-sided quote, the OMS uses a fresh last price.
With no fresh price at all, it refuses the order: `no fresh price to measure slippage against`.

**Slippage** is the average fill price against the arrival price, in basis points (bps).
A **positive** number is a **cost**: a buy filled above the arrival price, or a sell filled below
it. A negative number is a gain.

The detail view and the blotter show progress, average price, arrival price and slippage.
Slippage shows after the first fill.

## End of the window

At the end, the OMS cancels the open children. What happens to the rest depends on
`complete_at_end`.

By default, the **rest stays unfilled**. The OMS cancels the parent with the reason
`algo ended with <n> unfilled` and raises an `ALGO_INCOMPLETE` alert.

With `complete_at_end`, the OMS sends **one final child** for the rest. With a parent limit it is a
**limit order at that limit**, otherwise a **market order**. The venue must be open, and the price
must be fresh and inside the limit. If not, the rest stays unfilled as above.

A final market child that is still working after **3 slice intervals** is cancelled. A final limit
child gets much less time: the OMS cancels it on the next scheduler pass, within seconds.
Either way the rest is then unfilled and the alert is raised.

A rest below one lot ends the algo with one `ALGO_INCOMPLETE` alert.

## Trading hours

The OMS sends children only while the venue is open; at a closed venue, the schedule waits.
The end time is fixed, so the window can end while the venue is closed. The rest is then unfilled.

## Cancel

Cancelling the **parent** cancels its open children and stops the schedule. The fills the children
already have stay booked and stay in the parent. Cancelling **one child** cancels only that child,
and the algo goes on with the next slice.

The parent's cancel stands even when a child can't be cancelled. The answer is then `202` with a
body `{"warnings": [...]}`, one line per child. Without warnings the answer is the same as for any
order.

## Kill

A [kill](/trade/risk-and-kill/) covers the algo parents and the **orphaned children**
(a child whose parent is already over). It cancels the schedule and the working children, and it
halts trading, so no new child can start afterwards. A child that can't be cancelled shows in
`cancel_failures` of the kill report. A second kill sends the cancel again for a child that the
venue has not confirmed.

## Alerts

| Code | When |
|---|---|
| `ALGO_INCOMPLETE` | The window ended with quantity unfilled, or a rest below one lot is left. |
| `ALGO_STALLED` | A POV algo had no volume for 5 minutes, or 3 child refusals in a row stopped the algo. |

## Not in v1

- No pause or resume.
- No amend. To change an algo, cancel it and place a new one.
- Only from the API and the web app. FIX orders and strategy orders can't use an algo.
- Only market and limit orders. No stops, brackets, OCO or rolls.
- No [block orders](/trade/allocations/). No spread instruments.
- The algo's slippage figure uses the arrival price only.
  [Execution quality](/trade/reports/#execution-quality) also compares a finished parent with VWAP.
