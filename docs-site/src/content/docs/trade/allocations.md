---
title: Block orders and allocations
description: Trade once and book to many portfolios. Plans, rounding, checks, fees and the allocation report.
---

A **block order** lets you trade once for several portfolios. The venue sees one order on one account.
When the order is done, the OMS splits it among the portfolios in its own books.

## How a block works

You place the order in one portfolio, called the **staging portfolio**. The order carries a **plan** that
lists the child portfolios and each one's share.

Fills land on the staging portfolio first. When the order is done, the OMS moves the position to the
children, all at the same price, and each child then has its own position and P&L. The position moves at
cost, so the staging portfolio keeps no P&L from the split.

## Place a block order

In the order ticket, open **Advanced**, turn on **Allocate** and add the child portfolios. Pick one child
in the **Rest** column to take what rounding leaves over. The shares shown in the ticket are estimates from
the ordered quantity. The OMS splits what actually filled.

A block order can't also be an algo, bracket or OCO order, or be reduce-only or post-only.

In the API, send the `allocation` field in `POST /orders/submit`:

```json
{
  "order_id": "<new UUID>",
  "client_order_id": "blk-0001",
  "portfolio_id": "<staging portfolio>",
  "symbol": "AAPL",
  "venue": "IBKR",
  "side": "buy",
  "order_type": "limit",
  "time_in_force": "day",
  "limit_price": 190.5,
  "quantity": 1000,
  "allocation": {
    "mode": "percent",
    "legs": [
      { "portfolio_id": "<fund A>", "weight": 50, "residual": true },
      { "portfolio_id": "<fund B>", "weight": 30 },
      { "portfolio_id": "<fund C>", "weight": 20 }
    ]
  }
}
```

The staging portfolio can't be a child. Each child appears once, and at most one leg can be marked
`residual`.

## Plan modes

| Mode | Weights | Rule |
|---|---|---|
| `fixed` | Quantities | They must add up to the order quantity. |
| `percent` | Percentages | They must add up to 100. |
| `weight` | Any positive numbers | Only the ratio counts. |

In every mode the OMS splits by ratio. A `fixed` plan that fills in full gives exactly the fixed
quantities. A partly filled one is shared in the same proportions. A weight must be at least 0.00000001.

## Rounding

The OMS splits in whole lots, using the instrument's lot size. An instrument without one is split in units
of 0.00000001.

1. Each child gets its weighted share, rounded down to whole lots.
2. The remaining lots go one each to the children with the largest remainders. With equal remainders,
   the child earlier in the plan goes first.
3. Anything smaller than a lot goes to the **residual leg**: the one marked `residual`, or the first leg
   if none is marked.

The parts always add up to the filled quantity. A child can get 0, and then it gets no row.

For example, with lot size 100, 1,050 filled and weights 50 / 30 / 20, there are 10 whole lots. They split
5 / 3 / 2, which is 500 / 300 / 200. The remaining 50 goes to the residual leg, here the first one, for a
result of 550 / 300 / 200.

## When the allocation runs

The OMS allocates **once**, when the block is done, meaning filled, cancelled, rejected or expired. It
doesn't allocate fill by fill. It checks for done blocks every 5 seconds.

The split covers the total filled quantity, and every child books at the block's **average fill price**.
A cancelled or expired block allocates whatever it filled. A block with no fill allocates nothing.

Until the allocation, the position shows on the staging portfolio. A child's trade-time P&L starts when
it's allocated, not when the order filled.

## Checks at placement

The OMS checks every child when you place the block.

- Each child's planned share of the **ordered** quantity goes through
  [risk limits](/trade/risk-and-kill/) and [compliance](/trade/compliance/) on the child's own book, using
  the same rounding as above.
- The staging portfolio goes through the same checks with the **full** quantity.
- If any check refuses, the whole block is refused. For a child, the reason starts with
  `child <portfolio>:` and includes the rule's code, for example `compliance_blocked`.
- A block is never held for [approval](/trade/compliance/). If a child would need approval, the block is
  refused with `child_needs_approval`. If the staging portfolio would, the reason is
  `block_needs_approval`.
- The checks use each portfolio's current state. They don't count its shares of other open blocks.

The OMS doesn't check again at allocation time. The trade has already happened.

## Permissions

To place a block you need:

- the **can_allocate** right on the staging portfolio (**Trade** or **Manage** access) and the
  "Allocate block orders" grant, which users have by default
- the **orders.create** permission on the staging portfolio and on **every** child
- 2FA, in a web session

To read the report you need view access to the block order.

## Fees

Fees in the **quote currency** are split by allocated quantity, and the residual leg takes the rounding
remainder. Rebates are split the same way. A quote-currency fee that arrives after the allocation is split
on the next sweep, about 5 seconds later.

Fees in the base currency or any other currency aren't split. They stay on the staging portfolio, and the
report shows them as `UNSPLIT`. A manual allocation doesn't split any fees.

## Kill, halt and flatten

A [kill](/trade/risk-and-kill/) on a child portfolio also cancels open blocks that name it as a child.
Because one block serves all its children, the others lose the rest of the order too. Fills the block
already has are still allocated.

A child that's killed, halted or flattened before the allocation still gets its share, since the trade has
happened. The position shows up in the child, and you can close it there.

## When allocation fails

Sometimes the OMS can't allocate, for example when the staging position is smaller than the quantity to
move. Then it books nothing, sets the plan to `failed` with a reason and raises an `ALLOCATION_FAILED`
alert.

The position stays on the staging portfolio. A failed plan is final: the OMS doesn't retry it, and manual
allocation refuses a block that has a plan. Fix the cause, close the staging position with an order on the
staging portfolio, and book the same trade in each child portfolio yourself.

### Late fills

A fill can arrive after the allocation, for example as a correction from the venue. The OMS doesn't
allocate it. It raises one `ALLOCATION_FAILED` alert with the reason `late fill not allocated`. It checks
blocks allocated in the last 7 days for this. Handle the quantity by hand, as for a failed plan.

## Manual allocation

`POST /orders/{id}/allocations` moves quantity from a done order to other portfolios at the average price.

- The order must be done (terminal) and have **no plan**. Otherwise you get `409`.
- You need `can_allocate` on the order's portfolio, the "Allocate block orders" grant, view access to the
  order and **orders.create** on the order's portfolio and every target. A web session also needs 2FA.
- A target can't be the order's portfolio, each part must be positive, the total can't exceed the filled
  quantity and the staging position must cover each move. These errors answer `422`.
- An unknown order answers `403`, the same as no access.

You can call it more than once, up to the filled quantity.

## Allocation report

- `GET /orders/{id}/allocation-report` returns JSON. Add `?format=csv` for a CSV file. Any other value
  except `json` answers `400`.
- `GET /allocations` lists the blocks you can view. It takes `limit` (1 to 500, default 100) and `offset`.

The report has one row per child with the portfolio, planned weight, quantity, price, notional and fees by
currency. It also shows the plan `status` (`pending`, `done` or `failed`) and why a plan failed. A manual
allocation has the mode `manual` and weight 0.

Only children you may view are listed, and the `TOTAL` row covers just those. With partial access, it
isn't the total of the block. The `UNSPLIT` row shows fees that stayed on the staging portfolio.

## Limits

- Only market and limit orders can be blocks. Stops, brackets, OCOs and strategy orders can't.
- You can place blocks only through the API and the web app, not over FIX.
- A strategy portfolio can't be a child.
- A block uses one venue account. There are no venue sub-accounts.
- A block is allocated once. There's **no re-allocation**, and manual allocation doesn't work on a block.
  To correct a split, move quantity with normal orders.
- Quantities are exact up to about 90 million units. Above that, rounding errors can make the parts differ
  from the total, and the allocation can fail.
