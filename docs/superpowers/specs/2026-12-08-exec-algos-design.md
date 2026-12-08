# Execution algorithms (TWAP, VWAP, POV): design

Linear ERO-31. Date: 2026-12-08. Base: v0.34.0.

## Intent

A large order sent at once can move the market. The user sends one parent order with an algo.
The OMS cuts it into small child orders over time. The parent shows progress, average price and
slippage against the arrival price.

## What exists today

- **Parent and child orders.** `order_state.parent_order_id` (migration 0080) links a child to its parent.
  `contingency` (0090) says what kind: `bracket`, `oco`, or none (a roll leg).
  `order_entry::submit_roll` writes a parent and its legs. `ingest::apply::progress_parent` moves the parent's
  `cum_qty` and `avg_px` from its legs with the `RecordLegsFilled` command. The parent books no fill and holds no position.
  The order views already return `parent_order_id`.
- **Supervised, restart-safe tasks.** `stop_watch::supervise` and `run` read armed stops from the database on each pass.
  A poke or a 30 s timer starts a pass. `order_entry::trigger_stop` locks the order row, re-checks the status,
  gates it again with `risk_gate` (`Phase::Trigger`, `exclude_order = the stop`), and sends once.
  `allocations::finalize::supervise` uses the same pattern.
- **Status `armed`.** An open order that the OMS holds and that is not at a venue. `stop_watch` reads only `synthetic` rows,
  so another order can use `armed` without a clash.
- **Gates.** `risk_gate` runs the risk checks, then compliance, then may hold the order for approval (ERO-33).
  The `trigger` phase never holds. Block orders (ERO-32) gate each child at placement.
- **Kill.** `risk_kill::open_orders` lists open orders with no parent, or with a `contingency`, and cancels them.
  `order_entry::cancel_one` cancels an unrouted parent with its unrouted legs, and refuses a cancel on a leg that has no `contingency`.
- **Market data.**
  - `MarkStore` has bid, ask and last per instrument (no volume).
  - `live_bars` builds 1-minute bars from the trade stream, **with volume**, and `bar_store` saves them in `market_bar`
    (tier `1m` kept 30 days, `1h` kept 1 year, `1d` kept for ever). `volume` is NULL when the feed has no trade sizes.
    IBKR and venue bars fill the same table.
  - So there is stored history of volume per listing (for the VWAP curve) and a live volume per minute (for POV).
    There is no tick-by-tick volume in the OMS and no ready-made curve.
- **Venue hours.** `venue_calendar` and `valuation::session_open_instant` / `session_close_instant`. A venue may be 24/7.

## Goals

- Algo kinds: **TWAP** (equal slices over a window), **VWAP** (slices that follow the volume curve),
  **POV** (a set percent of market volume).
- The parent is one order. Its children are normal orders in the same portfolio and account, so positions, fees and P&L need no change.
- The parent shows progress, average price and slippage in bps against the arrival price.
- Exactly-once child placement. A restart, a second pass or two processes never send a slice twice.
- Cancel and kill stop the schedule and cancel the working children.
- Web: an Algo section in the ticket, children grouped under the parent in the blotter, progress in the detail sheet. A docs page.

## Non-goals

- No amend of a running algo. Cancel it and send a new one.
- No pause and resume.
- No algo on a stop, trailing stop, bracket, OCO, roll, block (allocation) or strategy order. No algo from FIX.
- No algo on a limit that is not a marketable price (see 8 for the child price rule).
- No smart venue routing, no dark pools, no hidden size. One venue account, as the parent.
- No second order path: children go through the same booking as any order.
- No compat shims. One user, prerelease. Public repo: no references to the user's servers.

## Decisions (my calls are marked **call**)

1. **The parent is a local order in status `armed`. A child has `parent_order_id` and `contingency = 'algo'`.** **call**
   A new table `algo_order` marks the parent and holds its settings. The parent never goes to a venue and holds no position.
   `armed` is "held by the OMS, not at a venue" and no reconciler path reads it. The web shows it as "working".
   A child with `contingency = 'algo'` is cancelled by itself (the kill already lists such orders), is not an OCO partner,
   and is ignored by `progress_parent` (that reads only `contingency IS NULL`). A new migration widens the CHECK.
2. **One scheduler, derived from the database.** `algos::run` (with `supervise`, like `stop_watch`) wakes on a poke or every 5 s.
   A pass reads `algo_order` rows in state `running`. The target of each pass is a pure function of the settings,
   the clock and the volume data. Nothing lives only in memory, so a restart loses nothing.
3. **Exactly-once slices.** Each due slice first claims a row in `algo_slice (order_id, seq)` (primary key) inside the
   transaction that places the child. The child's order id is `uuid_v5(parent_id, seq)`.
   A second pass or process fails the claim, or finds the order id taken, and does nothing.
   The parent row is taken `FOR UPDATE` and its status is checked again, as `trigger_stop` does, so a cancel or kill wins a race.
4. **Slices are catch-up, not fixed.** On each pass: `target_cum` = the quantity that should be done by now
   (TWAP: time share, VWAP: curve share, POV: percent of volume since start).
   `done_or_working` = filled quantity plus open child quantity. The slice is `target_cum - done_or_working`, rounded down to the lot.
   A child that was cancelled or rejected leaves a gap, and the next slice fills it. No separate retry logic.
5. **TWAP.** The window `[start_at, end_at]` is cut into slices of `slice_secs` (default 60, minimum 10).
   `target_cum(t) = qty * min(1, (t - start) / (end - start))`. One rule, no special cases.
6. **VWAP uses stored volume history, with a built-in fallback.** **call** The curve is the share of each 5-minute bucket of the venue
   session in the total volume, as the median over the last 20 sessions of `market_bar` data (tier `1m`, else `1h`).
   If the listing has fewer than 5 sessions with volume, a **built-in U-shaped curve** is used
   (equity-like: heavy at open and close; 24/7 venues: flat). The fallback is an approximation. The order says
   `curve_source: history | default`, and the docs say so. No per-user curve config in v1.
   `target_cum(t) = qty * curve_share(start_at .. t)`.
7. **POV uses stored and live minute volume.** **call** `market_volume(start, now)` = the sum of `market_bar.volume` since the start
   plus the open minute from `LiveBars::current`. `target_cum = participation * market_volume`. The own fills are in the market volume,
   so the real share stays at or below the set percent. POV is **refused at placement** if the listing has no
   volume in the last 24 h and no live trade stream (volume is NULL, for example a quote-only feed). A running POV with no volume
   for 5 minutes stops placing and raises one alert (`ALGO_STALLED`). It resumes when volume returns.
   Why not tick volume: the OMS has none, and one-minute resolution is enough for a slice of 30 s or more.
8. **Child order: a limit at the touch, capped by the parent limit.** **call** Buy at the ask, sell at the bid (from `MarkStore`, must be fresh and two-sided).
   With a parent limit, the price is the touch but never worse than the limit. If the touch is worse than the limit, the slice waits.
   A parent market order has no cap. The child is a limit order, GTC. The scheduler cancels a child that is still open
   when the next slice comes, and its quantity goes back into the next slice (see 4). Why: a limit never pays a gap, and a child that
   misses the touch does not stay behind a moved market. Not IOC, because not every venue accepts it.
9. **Slice limits.** A slice below `min_slice` (the lot size, or the venue minimum notional) is not sent. It adds to the next slice.
   A POV slice never goes above `participation * volume of the last minute * 2` per pass. **call** (a spike guard, simple constant).
   The slice never goes above the parent leaves quantity.
10. **End of the window.** At `end_at` the scheduler cancels the open child. If the parent is not done:
    - default: **leave it unfilled**. The parent is cancelled with the reason `algo ended with N unfilled` (a partial fill stays a partial fill)
      and one `ALGO_INCOMPLETE` alert is raised. **call**
    - `complete_at_end = true`: one last market child for the rest, gated like any child.
    The OMS does not trade past what the user chose. A market order at the end is a big surprise on a thin book.
11. **Trading hours.** A slice is placed only while the venue is open (24/7 venues always). Targets follow the clock, so after a closed
    period the next pass catches up, as far as `end_at` allows. At placement the window may start in the future.
    The window must be at most 24 h. The end must be after the start by at least 2 slices. **call**
12. **Gates.** **call**
    - The **parent** goes through `risk_gate` at placement with the **full quantity**, `Phase::Placement`, same as any order.
      It can be held for approval (ERO-33). On approval the algo starts (the start time moves to the approval time if it is already past).
      Compliance and approvals see one decision for the whole size.
    - Each **child** goes through `risk_gate` again with `Phase::Trigger` and `exclude_order = the parent`, as `trigger_stop` does.
      This runs the hard limits, the halt and kill state and the compliance blocks, and it never holds.
      The parent counts as working exposure for its full size, so it is left out for its own children.
    - A child that the gate refuses is not sent. The slice stays open, the reason is stored on the `algo_slice` row,
      and after 3 refusals in a row the algo is cancelled with that reason and an alert.
13. **Arrival price, progress, slippage.** The arrival price is the **mid** of the mark at acceptance (the last price if the mark has no two sides).
    It is stored once in `algo_order.arrival_px`. A market with no mark refuses the order (422).
    Progress is `cum_qty / original_qty` of the parent. The parent's `avg_px` is the quantity-weighted average of the children's fills.
    Both are written to the parent by a status-only `order_legs_filled` event, the same event that rolls use (`RecordLegsFilled`),
    in the fill transaction (`progress_parent` for an algo parent sums, it does not take the minimum).
    Slippage in bps is **computed on read**, not stored: `side_sign * (avg_px - arrival_px) / arrival_px * 10000`,
    with `side_sign` +1 for buy and -1 for sell. A positive number is a cost.
14. **Cancel and kill.** A cancel of the parent (`cancel_one`) sets the algo `canceled`, cancels the parent, and cancels each open child
    (a child at a venue gets a venue cancel request, as any order does). A kill lists the parent and the children (children have a `contingency`),
    so both paths are covered. The scheduler skips a parent that is not `armed` or `partially_filled`. A cancel of one child alone is allowed
    and acts as a skipped slice (see 4). Amend is refused.
15. **Origin.** API and web only. FIX and strategy orders with an algo are refused (422). **call** Why: no algo in the FIX tags today,
    and a strategy already controls its own timing.
16. **Allocations, stops and strategies.** A block order (an `allocation` plan) cannot also carry an algo. **call** The block allocates
    when it is done, and a parent that fills over hours makes the average price and the child checks harder to reason about.
    A stop, bracket, OCO, roll or trailing order cannot carry an algo.
17. **Parent type.** Market or limit, side buy or sell, time in force ignored (the window is the lifetime; the stored value is `gtc`).
    The parent needs `orders_create` on the portfolio, as any order. Children run as the parent's principal.
18. **Alerts.** `ALGO_INCOMPLETE` (end with a rest), `ALGO_STALLED` (no volume, no mark, or repeated refusals). One alert per parent and kind.

## Approaches

| | Choice | Why not the other |
|---|---|---|
| Parent state | `armed` + `algo_order` row (chosen) | A new status: every status match in the code and web changes. |
| Child link | `contingency = 'algo'` (chosen) | No contingency: a child cannot be cancelled alone and the kill skips it. |
| Slice rule | catch-up to a target (chosen) | Fixed slices with a retry list: more state, more edge cases. |
| Exactly-once | slice row + deterministic order id (chosen) | An in-memory "sent" set: lost on restart. |
| VWAP curve | history, default fallback (chosen) | Config only: the user must supply a curve for every listing. |
| POV volume | minute bars (chosen) | A tick feed: a new market-data path for little gain. |
| Child type | limit at the touch with a cap (chosen) | Market: pays the spread and ignores the parent limit. |

## Steps and release points

Plan tasks 1 to 8 ship the API and the scheduler (maths, store, volume inputs, placement, child placement,
progress and views, scheduler, cancel and kill). Task 9 is the web ticket and blotter. Task 10 is the docs page.
