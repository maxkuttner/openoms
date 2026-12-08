---
title: Risk limits and the kill switch
description: Set portfolio limits, stop trading with one button, and resume with the right rights.
---

Every order passes a risk check. This applies to orders from the cockpit, the API,
FIX and strategies. The OMS can also stop a portfolio or a person by itself.

## Trading states

A portfolio is in one of three states:

| State | What it allows |
|---|---|
| **Active** | All orders. |
| **Reducing** | Only orders that lower a position. |
| **Halted** | No new orders. Cancels are allowed. |

A strategy and an instrument can have a state too. The strictest state wins.

A state only gets stricter by itself. Only a person can loosen it, with **Resume**.

## Portfolio limits

Set the limits in **Admin → Portfolio limits**. All are optional.

| Limit | Meaning |
|---|---|
| Max daily loss | The most the portfolio may lose in one UTC day. |
| Max gross exposure | The sum of all absolute position values. |
| Max net exposure | The net of long and short position values. |
| Max open orders | The most working orders at one time. |

Rules:

- Limits use the **base currency** of the portfolio. The OMS does not convert
  currencies. A portfolio with no base currency skips the money limits.
- **Daily loss** is the Day P&L from the dashboard: quantity × (price − previous
  close). The day starts at 00:00 UTC.
- The OMS checks daily loss when a new price or fill arrives. It does not wait for an order.
- When the loss passes the limit, the portfolio goes to **Reducing**. If the
  limit says so, it goes to **Halted**. The OMS raises one `DAILY_LOSS` alert for each portfolio each day.
- Exposure limits never refuse an order that lowers exposure.
- An order that raises exposure is refused when the price is missing or older than 30 seconds.
- Working orders count toward the open-order limit. An order that only reduces a position is never refused by it. An order that flips the position is.
- To clear a limit, empty the field. The API clears a limit when you send `null`.
  A field you leave out keeps its value.

## The Kill button

The red **Kill** button is in the top bar. A confirm dialog opens first. Choose a scope:

| Scope | What it stops | Who may use it |
|---|---|---|
| **Own** | Your own orders. You are halted until you resume. | Traders |
| **Managed** | The portfolios you manage. | Portfolio managers |
| **All** | Every portfolio. | Admins |

A kill cancels the open orders in scope and sets the state to **Halted**. The open orders include armed
[stop orders](/trade/stop-orders/) and every waiting leg of a bracket or an OCO.
A kill on a portfolio also cancels the open [block orders](/trade/allocations/) that name it as a child.
The fills that such a block already has are still allocated.
A kill also cancels [algo](/trade/algos/) parents and their children, including children whose parent is already over.

**Flatten** is optional. It cancels the open orders, then sends orders to close the
positions, then halts. Flatten works for the Managed and All scopes. It does not work
for Own, because positions belong to portfolios.

A halted person can still send a flatten order. Every other order is refused.

A kill does not log out strategy FIX sessions. It does not change the state of a strategy.

### Two-factor sign-in

A kill without flatten needs no 2FA, so it is fast in an emergency. A kill with
flatten needs 2FA. Every resume needs 2FA.

## Resume rules

Use **Resume** in the status panel next to the Kill button.

- Resume needs the same scope as the kill, or a wider one.
- A person resumes their own halt.
- A portfolio manager resumes the portfolios they manage. A manager cannot undo an admin kill.
- An admin resumes anything.
- Nothing resumes by itself. Not at midnight, not when the loss recovers.
- After you resume a portfolio that is still over its daily loss limit, the
  limit is waived until the next UTC midnight, even if you change the limit in between. Without this, the portfolio would halt again at once.
- Resume of an already active target does nothing.

## Audit log

Every kill, resume and limit trip writes an entry. The entry holds the time, who did it,
the scope, and the portfolios it touched. A kill entry also holds the count of cancelled
orders. Changes to portfolio limits are logged with the old and new values.

The status panel shows the last 20 entries you may see.
