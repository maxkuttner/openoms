# Block orders and allocations: design

Linear ERO-32. Date: 2026-12-08. Base: v0.33.0.

## Intent

Trade once, book to many. A user sends one block order. When it is done, its fills are split
across several portfolios at one price. Each portfolio then has its own position and P&L.

## What exists today

- `allocation` table (migration 0012) and `POST /orders/{id}/allocations` (`handlers::create_allocations`).
  A caller with `can_allocate` moves quantity from the block order's portfolio to others, at the order's `avg_px`.
- `positions::persist_transfer` moves the position at cost. It realizes no P&L on the source.
  `replay_sql` replays transfers, so a rebuild keeps them.
- It is all manual. No plan, no rounding rule, no fee split, no checks on the targets, no report, no web.
- It also allows a transfer while the order still fills. A later fill then moves `avg_px`, so earlier targets get another price.

This feature keeps the transfer and fixes these gaps. It does not add a second booking path.

## Goals

- A block order carries an allocation plan: fixed quantities, percent, or weights.
- Every child portfolio gets the same price: the block's average fill price (VWAP).
- Positions and P&L are booked per child after the allocation.
- Each child's share is checked at placement. The block is refused if any child fails.
- Fees split pro-rata.
- An allocation report per block, as JSON and CSV.
- Web: an Allocate option in the ticket, block and child rows in the blotter, a report page. Docs page.

## Non-goals

- No re-allocation after the block is allocated. To fix one, move quantity with a normal order.
- No venue give-ups or sub-accounts. The venue sees one account.
- No allocation while the block is still working.
- No stops, brackets or OCO on a block. Market and limit only.
- No split of base-currency fees (see 8).
- No compat shims. One user, prerelease.

## Decisions (my calls are marked **call**)

1. **The block is a normal order in a normal portfolio.** **call** No new portfolio kind.
   The portfolio of the order is the staging book: the fill lands there first, and the transfer empties it.
   A plan row marks the order as a block. The venue sees the one account of the order (`account_id`).
   Allocation is internal bookkeeping.
2. **One booking path.** `allocations::apply` is the only caller of `persist_transfer`.
   The manual endpoint and the plan both use it. No fill is booked twice: the fill books once to the staging
   book, and the transfer moves it. A child never receives a fill event.
3. **Allocate at the end, not on each fill.** **call** A block is allocated once, when it is terminal
   (`filled`, or `canceled`/`expired` with `cum_qty > 0`). It then splits the cumulative quantity at the final `avg_px`.
   Per fill, each child would round on its own, and the sum of the rounded parts could drift from the block.
   At the end there is one total, one price and one rounding.
   Until then the staging book shows the position. A cancelled block allocates what it filled.
   A block with no fill ends as `done` with nothing to book.
4. **Plan = weights.** Mode `fixed` (weights are quantities, must sum to the order quantity),
   `percent` (must sum to 100), `weight` (any positive numbers).
   All three reduce to weights. A fixed plan that fills in full gives exactly the fixed quantities.
   A fixed plan that fills in part is shared by the same weights.
5. **Rounding is exact.** `allocations::split::split_qty(total, step, legs)` works in integers (1e-8 units), never floats.
   `step` is `instrument.lot_size`, or 1e-8 if none. Each leg gets `floor(total * w / sum_w)` in whole lots.
   The leftover lots go one each to the largest remainders (a tie goes to the earlier leg).
   A part of a lot that is left (the total is not a lot multiple) goes to the **residual leg**.
   The residual leg is the leg marked `residual`, else the first leg. **call**
   The sum of the parts equals the filled quantity exactly. A leg may get 0. A zero leg gets no row.
6. **Average price.** Every child books at the order's final `avg_px`, so the price is the same and the
   staging book keeps no P&L. The transfer sits at the allocation time, so a child's trade-time P&L starts
   there, not at the fill time. **call** Accepted for v1.
7. **Risk and compliance at placement.** For each child, `submit_inner` runs `risk_gate` on a copy of the order
   with the child's planned share (same rounding as step 5, on the order quantity) and `Phase::Placement`.
   - The block is refused if any child is refused. The reason names the child.
   - A child that would be **held** for approval refuses the block too (a block is never held). **call**
   - The staging portfolio goes through the gate with the full quantity, as today.
   - The check uses the child's state now. It does not count the shares of other open blocks. **call**
   Each child also needs `orders_create` on that portfolio. The caller needs `can_allocate` on the staging portfolio.
   At allocation time there is no new check: the trade is done, and the transfer is bookkeeping. **call**
8. **Fees.** Quote-currency fees (`order_fee.effect = 'quote'`) split by allocated quantity, with the same exact rounding
   (the residual leg takes the rest). A new table `allocation_fee` records each share. The staging book gets the rebate,
   the child gets the charge, and `replay_sql` replays them. A fee that arrives after the allocation is split on the next sweep.
   Base-currency and other fees stay on the staging book. The report lists them as "not split". **call**
9. **Kill and cancel.**
    - Killing a portfolio cancels open blocks that name it as a child, not only blocks that sit in it. **call**
      A block serves every child, so all children share its fate. A cancelled block still allocates what it filled.
    - A child that is killed or halted before allocation still receives its share. The trade has happened.
      It is visible and can be flattened after.
10. **Who allocates.** A sweep (`allocations::sweep`, about every 5 s, and on a poke after a terminal state)
    allocates terminal blocks. The plan row is the lock: `status = 'pending'` moves to `done` in the allocation transaction,
    under `FOR UPDATE`. A second pass or process finds nothing. A restart needs no rebuild.
11. **Failure is visible, not silent.** If allocation cannot run (the staging position is below the quantity, a child was deleted),
    the plan becomes `failed` with a reason, books nothing, and an alert is raised. The position stays on the staging book.
12. **The manual endpoint stays, with two fixes.** It works only on a terminal order with no plan, and each target
    needs `orders_create` (not only `positions_view`). **call** It can still be used in several calls up to `cum_qty`.
13. **Report.** `GET /orders/{id}/allocation-report` (JSON, or CSV with `?format=csv`) and `GET /allocations`
    (list of blocks the caller can view). A row per child: portfolio, planned weight, quantity, price, notional, fee by currency.
    A total row. Access follows `require_order_grant(View)` on the block, and children rows are shown only for portfolios
    the caller can view. **call**

## Approaches

| | Choice | Why not the other |
|---|---|---|
| When | at the end, once (chosen) | Per fill: many roundings, price drift, many transfers. |
| Venue account | one, allocation internal (chosen) | Venue sub-accounts: only some venues, a new routing path. |
| Block marker | plan row on a normal order (chosen) | A new portfolio kind: a second order path and more checks. |
| Rounding | integer lots, largest remainder (chosen) | Float split with a plug: can miss the total by a tiny amount. |
| Trigger | sweep over `pending` plans (chosen) | In the fill transaction: more locks on the hot path, and the fee can come later. |

## Steps and release points

Plan tasks 1 to 6 ship the API (split rules, plan store, booking core, finalize and sweep, placement with child checks, kill).
Tasks 7 to 9 (report, web, docs) can follow.
