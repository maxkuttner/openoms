---
title: Risk limits and the kill switch
description: Set portfolio limits, stop trading with one button, and resume with the right permissions.
---

Every order passes a risk check, whether it comes from the cockpit, the API, FIX or a strategy.
The OMS can also stop a portfolio by itself when it breaches a daily loss limit, and you can stop
trading with the Kill button.

## Trading states

A portfolio is in one of three states:

| State | What it allows |
|---|---|
| **Active** | All orders. |
| **Reducing** | Only orders that lower a position. |
| **Halted** | No new orders. Cancels are allowed. |

Strategies, and instruments within a portfolio, can have a state too. The strictest state wins.

The OMS only makes a state stricter on its own. A person has to loosen it, with **Resume** or by
setting the state back to Active under the portfolio limits. Both follow the [resume rules](#resume-rules).
A halted portfolio has to be resumed before it can be set to Reducing.

## Portfolio limits

Set limits under **Portfolio limits** on the **Admin → Trading → Risk limits** page. You need 2FA, the
"Set risk limits" grant (not given by default) and **Manage** access on the portfolio. Being an admin
doesn't replace the portfolio access. All limits are optional and must be above 0.

| Limit | Meaning |
|---|---|
| Max daily loss | The largest Day P&L loss the portfolio may have. |
| Max gross exposure | The sum of all absolute position values. |
| Max net exposure | The value of long positions minus short positions. |
| Max open orders | The most working orders at one time. |

### Currency

Money limits use the portfolio's **base currency**, and the OMS doesn't convert currencies for them.
A portfolio with no base currency skips the money limits. Daily loss and exposure only count positions in
the base currency, and an order for an instrument in another currency skips the exposure limits.

### Daily loss

Daily loss is the Day P&L of the open positions: quantity × (price − previous session's close).
Realized P&L from positions you've closed today isn't counted. A position with no price or no previous
close adds nothing, so a loss on it can go unnoticed.

The OMS checks the limit when a new price or fill arrives, and every 30 seconds. It doesn't wait for an
order. When the loss reaches the limit, the portfolio goes to **Reducing**, or to **Halted** if you set
**On breach** to that. The OMS raises a `DAILY_LOSS` alert at most once per portfolio per UTC day.

### Exposure and open orders

- Exposure includes working orders. Gross exposure takes, for each instrument, the side (buys or sells)
  that would leave the larger position. Net exposure is positions plus working buys minus working sells.
- Exposure limits never refuse an order that lowers exposure.
- While a gross or net limit is set, the OMS needs prices to check it. An order that isn't a plain
  reduction is refused if the order's instrument, or any other base currency position or working order
  in the portfolio, has no price from the last 30 seconds.
- Working orders count toward the open-order limit. The limit never refuses an order that only reduces a
  position. It does apply to an order that flips the position from long to short or back.

To clear a limit, empty the field. In the API, send `null`. A field you leave out keeps its value.

## The Kill button

The red **Kill** button is in the top bar. You see it if you can use at least one scope. It opens a
confirm dialog, where you choose the scope and click **Kill now**:

| Scope | Label in the dialog | What it stops | Who may use it |
|---|---|---|---|
| **Own** | My own orders and strategies | Your own orders and the strategies you own. You're halted until you're resumed. | Traders and portfolio managers |
| **Managed** | Portfolios I manage | The portfolios you manage. | Portfolio managers |
| **All** | Everything (all users) | Every portfolio. | Admins |

An **Own** kill cancels the orders you placed yourself. It also halts each strategy you're the
responsible user of and cancels that strategy's open orders. It doesn't cancel other people's
[block orders](/trade/allocations/). A halted strategy trades again after an admin clicks **Enable** on
the [strategies admin page](/trade/strategies/#stop-a-strategy).

A kill sets the state to **Halted** and then cancels the open orders in scope. These include armed
[stop orders](/trade/stop-orders/), orders waiting for [approval](/trade/compliance/), every waiting leg
of a bracket or OCO, and [algo](/trade/algos/) parents and their children, even children whose parent has
already ended. A kill on a portfolio also cancels open block orders that name it as a child. Fills that a
block already has are still allocated.

One failed cancel doesn't stop the rest. The **Kill done** dialog lists what was cancelled and what
failed, so check it.

A kill doesn't log out strategy FIX sessions. A **Managed** or **All** kill doesn't change the state of a
strategy, but orders for a halted strategy portfolio are still refused.

### Flatten

Flatten is optional and closes the positions as well. It works for the **Managed** and **All** scopes,
but not for **Own**, because positions belong to portfolios. You need the right to lift any state that's
already set on the portfolios.

The OMS sets the portfolios to Reducing, cancels the open orders, sends the closing orders and then halts.

The closing orders are **limit orders**, good till cancelled, priced 5% through the mid price (a strategy
portfolio uses its own price band). They aren't market orders, so in a fast market they can stay unfilled
after the halt. The OMS can't send one if it has no reference price or no account has traded the
instrument, and the risk check can still refuse one. These show up as flatten failures in the
**Kill done** dialog.

A personal halt doesn't block the closing orders of a later kill with flatten. Every other order from a
halted person is refused.

### Two-factor sign-in

A kill without flatten doesn't ask for 2FA, so it's fast in an emergency. A kill with flatten needs a
2FA session, and so does every resume. API keys are never asked for 2FA.

## Resume rules

To resume, click the **Risk** button next to **Kill** (it reads **Risk (n halted)** when something is
halted) and use **Resume** in the **Risk status** dialog.

- An admin can resume anything.
- A person can resume their own halt.
- A portfolio manager can resume the portfolios they manage, but can't undo an admin kill. A manager can
  also lift the personal halt of anyone who shares a portfolio they manage.
- A trader can't resume a portfolio.
- Nothing resumes by itself, at midnight or when the loss recovers.
- If you resume a portfolio that's still over its daily loss limit, the limit is waived until the next
  UTC midnight, even if you change it in the meantime. Otherwise the portfolio would halt again at once.
- Resuming something that's already active does nothing.

## Audit log

Every kill, resume and limit breach writes an entry with the time, who did it, the scope and the
portfolios affected. A kill entry also records how many orders were cancelled. Changes to portfolio limits
are logged with the old and new values.

The **Risk status** dialog shows the last 20 entries you may see.
