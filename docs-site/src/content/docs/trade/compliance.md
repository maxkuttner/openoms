---
title: Compliance and approvals
description: Restricted instruments, portfolio rules and approval of large orders. Who may approve and what is blocked.
---

Compliance checks policy: what you may trade and who must agree. It is separate from
[risk limits](/trade/risk-and-kill/), which protect money. An admin sets three things:

- The **restricted list**.
- **Portfolio rules**.
- An **approval threshold** per portfolio.

Admins set them in **Admin > Trading > Compliance**. Every change writes a risk event.

## Order of checks

Every order passes the same gate. This applies to orders from the cockpit, the API,
FIX and strategies. The gate runs in this order:

1. Halt and strategy checks.
2. Portfolio state and [risk limits](/trade/risk-and-kill/).
3. The restricted list and the portfolio rules. A failed check refuses the order.
4. The approval threshold. An order above it waits.

A refusal from compliance has the reason `compliance:<rule>`. It shows in the order timeline.

## Restricted list

An admin puts an instrument on the list in one of two modes:

| Mode | Effect |
|---|---|
| **Block** | Nobody may open a position in the instrument. |
| **Allow groups** | Only members of the chosen user groups may open a position. |

An allow list with no group left allows nobody. An admin has no bypass.

## Portfolio rules

An admin can set these rules on a portfolio:

- **No instrument class**, for example no options.
- **No asset class**, for example no crypto.
- **Long only**. The portfolio may not go short.

### Long only counts working sells

For long only, the OMS counts the sell orders that are still open. A sell is
refused when its quantity plus the open sells is more than the long position.
Cancel an open sell or stop first.

The open sells of the same bracket or OCO group do not count. Only one
leg of such a group fills.

## Closing is never blocked

An order that only reduces the position is not refused by the restricted list or
by a class rule. The order must be on the opposite side and must not be larger than the position.
An order that turns a long position into a short one is not a closing order.

One exception: **long only** applies to a sell that closes. It refuses the sell
when the open sells would sell more than you own.

A flatten order and a kill flatten are never held.

## Approval of large orders

An admin sets a **threshold** and a **timeout** for a portfolio. The threshold is a notional
(price x quantity x contract size) in the base currency of the portfolio. The portfolio must have a base currency.
The default timeout is 24 hours.

An order above the threshold gets the status **pending_approval**. The OMS holds it.
The venue does not know it. The order counts as an open order and as working exposure.

The OMS holds an order that it cannot value. It has no price, or the currency is not the base currency.

### What is not held

- **Closing orders** are never held. Exits do not wait for a second person.
- **Strategy orders** are refused, not held. The reason is `approval_required`.
- **Bracket and OCO orders** are refused, not held. The reason is `approval_needs_plain_order`.
  Place a plain order, or use a lower notional.
- A stop that fires or a bracket leg that is released is refused or sent. It is never held.
- A native bracket exit leg goes out with the entry. The OMS does not check it again when it triggers. The entry was checked.

### Who may approve

A person with the permission **orders.approve** on the portfolio. The role **pm** has it.
Admins may approve too.

**You cannot approve your own order.** The OMS enforces this on the server. The queue shows your
own orders, but Approve is off for them.

Approve and reject need an MFA session, like other sensitive actions.

### The approvals queue

Open **Approvals** in the sidebar. The queue lists held orders on the portfolios where you may approve.
It shows the reason, the notional and the time left. It updates every few seconds.
If you may not approve anywhere, the queue is empty.

- **Approve** runs the checks again at the current price. This includes risk limits,
  the restricted list and the portfolio rules. If one refuses the order, the OMS cancels it with that reason.
  If all pass, the OMS sends the order to the venue.
  A held synthetic stop is armed, not sent.
- If the broker is not connected, the approval fails and the order stays held.
- **Reject** needs a reason. The OMS cancels the order with the reason.

The submitter can also cancel a held order.

### Timeout

A held order that nobody decides is canceled when the timeout ends. The reason is
`approval timed out`. The OMS checks once a minute.

## Kill

The [kill switch](/trade/risk-and-kill/) cancels held orders like all other open orders.
A halted submitter's held order is canceled when someone tries to approve it.

## Audit

Every decision is an order event. Open an order in **Orders** to see its timeline:

| Event | Meaning |
|---|---|
| `compliance_checked` | The checks ran. It shows pass or hold and the rules that applied. |
| `approval_requested` | The order was held. It shows the reason. |
| `approval_granted` | An approver approved it. |
| `approval_rejected` | An approver rejected it, with the reason. |

The blotter shows **awaiting approval** next to a held order. A refused order has the status
**rejected** and the compliance reason. A canceled held order shows why it was canceled.
Approvals, rejections, timeouts and setting changes also write risk events.
