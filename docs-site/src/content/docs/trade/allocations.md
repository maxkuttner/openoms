---
title: Block orders and allocations
description: Trade once, book to many portfolios. Plans, rounding, checks, fees and the allocation report.
---

A **block order** is one order that is shared among several portfolios after it is done.
The venue sees one order on one account. The split is internal bookkeeping in the OMS.

## How a block works

- You place the order in one portfolio. This is the **staging portfolio**.
- The order has a **plan**: a list of child portfolios and a share for each.
- The fills land on the staging portfolio first.
- When the order is done, the OMS moves the position to the children. Every child gets the same price.
- Each child then has its own position and P&L.

The staging portfolio keeps no P&L from the split. The move is made at cost.

## Place a block order

In the order ticket, open **Advanced**, turn on **Allocate** and add the child portfolios.
The shares in the ticket are estimates from the ordered quantity: the OMS splits what was filled. The **Rest** leg takes what the rounding leaves. A block order cannot also use an algo.
You can also send the `allocation` field in `POST /orders/submit`:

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

The staging portfolio cannot be a child.

## Plan modes

| Mode | Weights | Rule |
|---|---|---|
| `fixed` | Quantities | They must add up to the order quantity. |
| `percent` | Percentages | They must add up to 100. |
| `weight` | Any positive numbers | Only the ratio counts. |

All three modes become weights. A `fixed` plan that fills in full gives exactly the fixed
quantities. A `fixed` plan that fills in part is shared by the same weights.
A weight must be at least 0.00000001.

## Rounding

The split is exact. The OMS uses whole lots (the lot size of the instrument).

1. Each child gets its weighted share, rounded down to whole lots.
2. The lots that are left go one each to the children with the largest remainders.
   If two remainders are equal, the earlier child in the plan goes first.
3. A part of a lot that is still left goes to the **residual leg**.
   This is the leg marked `residual`. If none is marked, it is the first leg.

The parts always add up to the filled quantity. A child can get 0. A child with 0 gets no row.

Example: lot size 100, filled 1,050, weights 50 / 30 / 20. The whole lots are 10. They split
as 5 / 3 / 2, which is 500 / 300 / 200. The 50 that is left goes to the residual leg.
The result is 550 / 300 / 200.

## When the allocation runs

The OMS allocates **once**, when the block is done. It does not allocate on each fill.

- The split uses the total filled quantity and the **average fill price** of the block.
  Every child books at that price.
- A block that is cancelled or has expired allocates the quantity that it filled.
- A block with no fill ends with nothing to book.
- Until the allocation, the position shows on the staging portfolio.

A child's trade-time P&L starts at the allocation time, not at the fill time.

## Checks at placement

The OMS checks every child when you place the block.

- Each child's planned share of the **ordered** quantity goes through
  [risk limits](/trade/risk-and-kill/) and [compliance](/trade/compliance/), on the child's own book.
  The share uses the same rounding as above.
- The staging portfolio goes through the same checks with the **full** quantity, on its own book.
- If one check refuses, the whole block is refused. The reason starts with
  `child <portfolio>:` and has the code of the rule, for example `compliance_blocked`.
- If one child would need an [approval](/trade/compliance/), the block is refused
  (`child_needs_approval`). A block is never held. If the staging portfolio would need an approval,
  the block is refused too (`block_needs_approval`).
- The checks use the state of each portfolio now. They do not count the shares of other open blocks.

No check runs at allocation time. The trade has happened, and the move is bookkeeping.

## Permissions

- You need **can_allocate** on the staging portfolio.
- You need **orders_create** on the staging portfolio and on **every** child.
- To read the report you need view access to the block order.

## Fees

- Fees in the **quote currency** are split by allocated quantity, with the same exact rounding.
  The residual leg takes the rest. The staging portfolio gets the rebate and each child gets its charge.
- A fee that arrives after the allocation is split on the next sweep (about every 5 seconds).
- Fees in the base currency or in any other currency are **not split**. They stay on the staging portfolio.
  The report shows them as `UNSPLIT`.

## Kill, halt and flatten

- A [kill](/trade/risk-and-kill/) on a child portfolio also cancels the open blocks that name it as a child.
  The block serves all children, so all children share its fate.
  The fills that the block already has are still allocated.
- A child that is killed, halted or flattened before the allocation still gets its share.
  The trade has happened. The position shows in the child and you can close it there.

## When allocation fails

The OMS cannot allocate in some cases. For example, the staging position is smaller than the
quantity to move, or a child was deleted. Then the OMS:

- books nothing,
- sets the plan to `failed` with a reason, and
- raises an `ALLOCATION_FAILED` alert.

The position stays on the staging portfolio. A failed plan is final: the OMS does not retry it,
and manual allocation refuses a block that has a plan. To fix it, fix the cause, then close the
staging position with an order on the staging portfolio and book the same trade in each child
portfolio yourself.

### Late fills

A fill can arrive after the allocation, for example from a venue correction. The OMS does not allocate it.
It raises one `ALLOCATION_FAILED` alert with the reason `late fill not allocated`.
Handle that quantity by hand, as for a failed plan.

## Manual allocation

`POST /orders/{id}/allocations` moves quantity from a done order to other portfolios at the average price.

- The order must be done (terminal). Otherwise the answer is `409`.
- The order must have **no plan**. Otherwise the answer is `409`.
- You need `can_allocate` on the order portfolio and **orders_create** on every target.
- A target cannot be the order portfolio. The parts must be positive. The sum cannot be more than the filled quantity.
  The staging position must cover each move. These errors answer `422`.
- An unknown order answers `403`, the same as no access.

You can call it more than once, up to the filled quantity.

## Allocation report

- `GET /orders/{id}/allocation-report` answers JSON.
  Add `?format=csv` for a CSV file. Any other format answers `400`.
- `GET /allocations` lists the blocks that you can view. It takes `limit` (1 to 500, default 100) and `offset`.

The report has one row for each child: portfolio, planned weight, quantity, price, notional and fees
by currency. It shows the plan `status` (`pending`, `done` or `failed`) and the reason if the plan failed.
A manual allocation has the mode `manual` and weight 0.

Only the children that you may view are listed. The `TOTAL` row covers only those rows, so for a
user with partial access it is not the total of the block. The `UNSPLIT` row shows the fees that
stayed on the staging portfolio.

## Limits

- Market and limit orders only. Stops, brackets, OCO and strategy orders cannot be blocks.
- Only from the API and the web app. FIX orders cannot be blocks.
- A strategy portfolio cannot be a child.
- One venue account for the block. There are no venue sub-accounts.
- **No re-allocation.** A block is allocated once. To correct it, move quantity with a normal order
  or with the manual allocation.
- A child's trade-time P&L starts at the allocation time.
- Base-currency fees stay on the staging portfolio.
- The quantity is exact up to about 90 million units. Above that, the OMS may refuse the plan.
