---
title: Compliance and approvals
description: Restricted instruments, portfolio rules and approval of large orders, including who may approve and what gets blocked.
---

Compliance checks policy: what you may trade, and who has to agree. It's separate from
[risk limits](/trade/risk-and-kill/), which protect money. An admin can set up three things:

- a restricted list of instruments
- rules for a portfolio
- an approval threshold for a portfolio

These are set in **Admin > Trading > Compliance**. Every change writes a risk event.

## Order of checks

Every order passes the same checks, whether it comes from the cockpit, the API, FIX or a strategy. They
run in this order:

1. Halt and strategy checks.
2. Portfolio state and [risk limits](/trade/risk-and-kill/).
3. The restricted list and the portfolio rules. A failed check refuses the order.
4. The approval threshold. An order above it waits.

A compliance refusal has the reason `compliance:<rule>`, and it shows in the order timeline.

## Restricted list

An admin puts an instrument on the list in one of two modes:

| Mode | Effect |
|---|---|
| **Block** | Nobody may open a position in the instrument. |
| **Allow groups** | Only members of the chosen user groups may open a position. |

The OMS checks the person who submits the order, and admins get no exception. You can't save an allow
list with no groups. If all its groups are deleted later, the list allows nobody.

## Portfolio rules

A portfolio can have these rules:

- **No instrument class**, for example no options.
- **No asset class**, for example no crypto.
- **Long only**: the portfolio may not go short.

### Long only counts working sells

Under long only, the OMS counts the sell orders that are still open. A sell is refused when its quantity
plus the open sells is more than the long position. Cancel an open sell or stop first.

Open sells in the same bracket or OCO group don't count, because only one leg of the group fills.

## Closing is never blocked

The restricted list and the class rules don't refuse an order that only reduces a position. Such a
closing order is on the opposite side and no larger than the position. An order that turns a long
position into a short one isn't a closing order.

**Long only** is the exception: it can refuse a closing sell if your open sells together with it would
sell more than you own.

Flatten orders, including the ones from a kill with flatten, skip compliance altogether. They aren't
refused or held.

## Approval of large orders

An admin sets a **threshold** and a **timeout** for a portfolio. The threshold is a notional value
(price × quantity × contract size) in the portfolio's base currency, so the portfolio must have one. The
timeout can be from 1 minute to 7 days and is 24 hours by default.

An order strictly above the threshold gets the status **pending_approval**. The OMS holds it, and the
venue doesn't know about it. It still counts as an open order and as working exposure. To value the order,
the OMS uses the limit price, otherwise the stop price, otherwise the current market price.

The OMS also holds an order it can't value, because it has no price or the instrument isn't quoted in the
base currency.

### What is not held

- Closing orders are never held, so exits don't wait for a second person.
- Strategy orders above the threshold are refused. The reason is `approval_required`.
- Bracket, OCO and roll orders above the threshold are refused with `approval_needs_plain_order`.
  Place a plain order, or keep the notional below the threshold.
- A stop that fires or a bracket exit that's released is either refused or sent, never held.
- A native bracket exit goes to the venue with the entry. The OMS doesn't check it again when it
  triggers, because it checked the entry.

### Who may approve

You need the permission **orders.approve** on the portfolio, which comes with the role **pm**
(**Manage** access). This applies to admins too: being an admin isn't enough on its own.

**You can't approve or reject your own order.** The server enforces this. The queue lists your own
orders, but Approve is disabled for them.

In a web session, approving and rejecting need 2FA.

### The approvals queue

Open **Approvals** in the sidebar. The queue lists held orders on portfolios where you may approve, with
the reason, the notional and the time left. It refreshes every few seconds. If you may not approve
anywhere, it's empty.

**Approve** runs the checks again at the current price, as the person who submitted the order. That
includes the halt state, risk limits, the restricted list and the portfolio rules. If a check refuses the
order, the OMS cancels it with that reason. It also cancels the order if the venue can't take it. If
everything passes, the OMS sends the order to the venue, except that a held synthetic stop is armed and a
held algo order starts.

Approval fails and the order stays held if the broker isn't connected, or if there's no fresh price to
start an algo. An order that has passed its timeout can't be approved.

**Reject** needs a reason. The OMS cancels the order with that reason.

The person who submitted a held order can also cancel it.

### Timeout

If nobody decides on a held order before its timeout, the OMS cancels it with the reason
`approval timed out`. It checks once a minute.

## Kill

The [kill switch](/trade/risk-and-kill/) cancels held orders like any other open order. If the submitter
is halted when someone tries to approve their order, the order is cancelled.

## Audit

Every decision is recorded as an order event. Open an order in **Orders** to see its timeline:

| Event | Meaning |
|---|---|
| `compliance_checked` | The checks ran. It records pass or hold and the rules that applied. A pass is only recorded when rules applied. |
| `approval_requested` | The order was held. It shows the reason. |
| `approval_granted` | An approver approved it. |
| `approval_rejected` | An approver rejected it, with the reason. |

The blotter shows **awaiting approval** next to a held order. A refused order has the status
**rejected** and the compliance reason. A held order that was cancelled shows why. Approvals, rejections,
timeouts and setting changes also write risk events.
