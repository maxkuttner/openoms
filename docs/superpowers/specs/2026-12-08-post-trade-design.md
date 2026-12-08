# Post-trade reporting: design

Linear ERO-34. Date: 2026-12-08. Base: v0.35.0.

## Intent

Accountants, funds and auditors ask four things after the trade:
how good were the fills (TCA), what happened in a portfolio on a day (statement),
the same numbers in a file (CSV), and a copy of every execution in their own system (FIX drop copy).
All four read what the OMS already books. None of them writes to a book.

## What exists today

- **Arrival price.** ERO-31 stores `algo_order.arrival_px` and `arrival_at` for an algo parent.
  `algos::place::fresh_price(mark, now)` is the rule: the mid of a two-sided mark, else the last price,
  and a mark older than `strategies::guard::MAX_MARK_AGE` (30 s) is no price.
  `algos::schedule::slippage_bps(side, avg_px, ref_px)` is the sign rule: positive is a cost, for a buy and a sell.
  A plain order has no arrival price.
- **Bars.** `market_bar` holds 1-minute bars (kept 30 days), 1-hour bars (1 year) and daily bars.
  `origin = 'built'` rows come from the trade stream and have volume in trade units.
  A `venue` row may be in other units (IBKR history can be in lots of 100), so `algos::volume` reads `built` rows only.
  `volume` is NULL when a feed has no trade sizes.
- **Closes.** `daily_close(instrument_id, session_date, price, kind, source)` (migration 0081) is a stored official close
  per listing and venue session. `closes::run` fills it. Day P&L reads it for the baseline.
  So a historical close store exists. It holds closes only, not intraday prices.
- **Positions and fees.**
  - `positions::replay_sql()` is one ordered list of every input to a position: fills, quote and base fees,
    allocation transfers and fee shares, and reported fills of colo strategies. The order is `trade_at` first
    (venue time, else booking time), so a prefix of the list is the position at a time.
  - `positions::replay(rows)` folds that list with `PositionMath`. It is private today.
  - `order_fee` holds each fee with its currency and effect (`quote`, `base`, `other`). Fees are never converted.
  - `positions::value` and `positions::load` give class, currency, contract size and the value of a holding at a price.
  - Amounts are in the currency of the instrument. The OMS does no FX. `portfolio.base_currency` is a label.
- **Orders.** `order_state.origin` (`API`, `FIX`, `FLATTEN`), `last_trade_at`, `parent_order_id`, `contingency`.
  A strategy owns one portfolio (`strategy.portfolio_id` is UNIQUE), so "per strategy" is "per the portfolio of a strategy".
  An algo parent books no fill of its own. Its `cum_qty` and `avg_px` come from its children.
  Fill events carry `execution_id`, `fill_qty`, `fill_price`, `cum_qty`, `leaves_qty`, `avg_px`, `venue`.
- **Reports.** ERO-32 `allocations::report` has JSON and CSV (`?format=csv`). It guards a cell that starts with
  `= + - @ tab CR`, quotes commas, quotes and line breaks, and adds quantities in integer 1e-8 units.
  Its `num` and `text` are private. It is the only CSV code in the repo.
- **FIX.** `crates/gateway/src/fix_acceptor` is a TLS acceptor (QuickFIX, FIX 4.4) for strategies.
  - It has one port and one certificate (`[fix_acceptor]` in the config), and a fixed list of sessions per start.
  - `ResetOnLogon = Y` and a memory store. Sequence numbers restart at each Logon.
  - What a session missed is sent by the core from the event store: migration 0037 `fix_report_queue`
    is filled by a trigger on `order_event`, and `strategies::session::replay` sends it and deletes each row after the send.
    The queue replaced a position cursor, because `order_event.global_position` commits out of order.
  - `ClientReport::Exec` encodes an ExecutionReport (35=8). `LogonCheck` decides a Logon.
  - Reports reach strategies for `origin = 'FIX'` orders only.
  - The venue sessions (IBKR 4.2, Binance 4.4) are initiators in `crates/gateway/src/fix`. They are not touched here.
- **Auth.** `authz::require(Permission::PositionsView)` per portfolio, `visible_portfolios`, `require_order_grant(View)`.
  `require_mfa` guards writes only: "Reads never call it".
- **Not there.** No cash ledger, no FX, no price history except bars and `daily_close`, no timezone on a portfolio,
  no statement, no CSV other than the allocation report, no drop copy.

## Goals

- TCA per order and per strategy (or portfolio): slippage against the arrival price and against the market VWAP.
- A daily statement per portfolio: opening and closing positions, trades, fees, realized P&L, and total P&L when the closes exist.
- CSV for accounting: the statement sections, a trade list and a fee list for any date range, and the TCA table.
- A FIX drop copy: a downstream system gets an ExecutionReport for every execution of the portfolios it is allowed to see.
- Web: a TCA page, a Statements page with a date picker and CSV buttons. Docs pages.

## Non-goals

- No cash ledger, no cash balance, no FX conversion, no base-currency total. Amounts stay in the instrument currency.
- No stored statement and no signed statement. The OMS is not a book of record (see 7).
- No fee, commission or tax lot report. No realized P&L by lot. No wash-sale or cost-basis method other than the average cost the OMS already uses.
- No intraday price store. TCA uses bars, the statement uses `daily_close`.
- No TCA for reported fills of colo strategies (no order, no arrival price).
- No implementation-shortfall decomposition (delay, impact, opportunity cost). Two benchmarks only.
- No drop copy of fees, positions or alerts. No drop copy from a venue to the OMS (that is order recon).
- No web page to manage drop copy sessions. REST only in this release.
- No compat shims. One user, prerelease. Public repo: no references to the user's servers.

## Decisions (my calls are marked **call**)

### TCA

1. **Every order gets an arrival price at acceptance.** **call**
   Two nullable columns on `order_state`: `arrival_px` and `arrival_at`.
   They are set when the order passes the gates, with the ERO-31 rule (`fresh_price`, 30 s).
   A stale or missing mark leaves them NULL. The order is still accepted. Unlike an algo, a plain order never fails for this.
   An order that waits for approval, and a stop that triggers later, get the price again at approval and at trigger.
   The benchmark is the market when the order starts to work, not when it was typed.
   Old orders stay NULL and are shown as "not measured". No backfill: a guess would be wrong.
2. **An algo parent keeps `algo_order.arrival_px`.** TCA reads `COALESCE(order_state.arrival_px, algo_order.arrival_px)`.
   An algo child is not measured on its own: the parent is the order.
   A roll parent (no own fill) is not measured. Its legs are.
3. **VWAP benchmark = interval VWAP of stored 1-minute `built` bars.** **call**
   Window: from the start of the order to its last fill. The start is the arrival time, or the algo `start_at` if later.
   Bar price: the typical price `(high + low + close) / 3`, weighted by volume. Minutes with NULL volume are skipped.
   A minute that opened before the window start or at the end instant is left out (whole minutes only, as `market_volume`).
   If fewer than 80 % of the minutes in the window have a stored `built` volume, there is no VWAP and a reason ("not enough volume data").
   An order shorter than one minute uses the minute bar that holds it. That bar is a coarse benchmark. The page says so.
   Why not trade-by-trade VWAP: the OMS keeps no tick data.
   Why `built` only: `venue` volume can be in other units (IBKR lots).
4. **TCA is computed once and stored (`order_tca`).** **call**
   A sweep writes the row after the order is terminal and its last fill is at least 3 minutes old (the bars are saved by then).
   The row is never updated. 1-minute bars are pruned after 30 days, so a lazy calculation would fail on an old order.
   A row with no arrival price or no VWAP is still stored, with a reason, so the page can say why.
   A late fill after the row exists (a recon adoption) does not change it. **call** One user, rare. Noted in the docs.
5. **Slippage sign.** Reuse `slippage_bps`. Positive is a cost: a buy above the benchmark or a sell below it. Two numbers per order:
   `slippage_arrival_bps` and `slippage_vwap_bps`. Either can be NULL.
6. **Per strategy = per the portfolio of a strategy.** **call** `GET /tca?group=strategy` groups orders by `strategy.code` of the order's portfolio.
   Orders in a portfolio without a strategy fall in the group `(none)`. `group=portfolio` groups by portfolio code.
   A group row is the notional-weighted mean of the order slippage, **per currency** (never mixed), with `orders` and `measured` counts,
   so a reader sees how many orders have no number. Weight = `filled_qty * avg_px * contract_size`, stored on the order row.
7. **No benchmark claim beyond the data.** The page shows the arrival time, the VWAP window, the bar count and the reason when a number is missing.

### Statement and exports

8. **A day is a UTC calendar day.** **call** A portfolio has no timezone, and the OMS trades 24/7 venues.
   The statement for `date` covers `[date 00:00 UTC, date+1 00:00 UTC)`. Only a finished day is allowed (before today UTC). Later: a per-portfolio timezone.
9. **On demand, not stored.** **call** The statement is computed from the event log, the same inputs as the position rebuild.
   It is not a book of record: a late recon fill or a trade-time fix changes a past day when it is regenerated. That is correct, and the docs say it.
   The response has `generated_at`. Stored and signed statements are a later step if an auditor asks.
10. **Positions as of a time come from the replay list.** Add `positions::as_of(conn, portfolio, cutoff)` that folds the prefix with
    `trade_at < cutoff`. Opening = as of day start. Closing = as of day end. Realized P&L of the day = closing minus opening (fees are in it).
    No second position engine, so the statement matches the Positions page for any day with no later input.
    A position with quantity 0 appears only if it traded that day.
11. **Marks: stored closes only.** **call** A line is valued with the latest `daily_close` of its listing with `session_date <= day`, at most 7 days back.
    The line shows `close_date` and `close_kind`. Without a close, the value fields are NULL with `no_price_reason`. They are never 0.
    `total_pnl = (realized_close + unrealized_close) - (realized_open + unrealized_open)`. It is NULL if either end has no close
    (a flat end needs none). It is the number an accountant can check by hand. Day P&L on the live page may differ: it uses live marks.
    The statement never reads live marks. So it needs no price store that does not exist.
12. **Sections.** `summary` (per currency: realized P&L, fees by currency, total P&L, unpriced lines), `positions` (open and close lines),
    `trades` (one row per fill, per allocation transfer, per reported fill), `fees` (one row per `order_fee`, with its effect).
    A trade row: time, order id, portfolio, instrument, side, quantity, price, execution id, venue, source (`fill`, `allocation_in`, `allocation_out`, `reported`).
    Fee rows are placed on the day of the fill they belong to (the same rule the replay uses), else on the booking day.
13. **Exports.** Statement sections as CSV (`?format=csv&section=`), and range exports of trades and fees (`from`, `to` UTC dates, at most 366 days,
    at most 50 000 rows, else 422 "narrow the range"). TCA as CSV too. All use one shared CSV module extracted from the allocation report
    (formula guard, quoting, 8-decimal numbers, integer-unit totals). Money columns are numbers with a currency column, never a symbol in the cell.
    The allocation report CSV does not change by one byte.
14. **Access.** The caller needs `PositionsView` on the portfolio (statements, trades, fees, positions).
    TCA of one order needs view access on the order. The TCA summary and its CSV cover the portfolios the caller can view with `PositionsView`.
    No MFA: these are reads, like every other read. **call** A CSV download writes an `audit_event` row (`export.download`, with portfolio, kind, range, rows).
    So an auditor can see who took data out.

### FIX drop copy

15. **The OMS is the acceptor, on the existing FIX acceptor.** **call** The downstream system is the initiator and logs on over TLS.
    Same port and certificate as the strategy sessions (`[fix_acceptor]`). No new config keys. If the acceptor is not configured, no drop copy runs.
    Why not an initiator from the OMS: it needs the downstream's host, port and certificate in config, a store that survives restarts,
    and a second QuickFIX role in the process. The acceptor already has TLS, password logon, address allow-list, restart and a test client.
    A drop copy is the same as a strategy session that only receives.
16. **Sessions are rows.** Migration 0097: `drop_copy` (code, sender_comp_id, target_comp_id, bcrypt password hash, allowed addresses,
    `portfolio_ids UUID[]` NULL = every portfolio, `enabled`). `UNIQUE(sender_comp_id, target_comp_id)`, and the pair may not be a strategy's pair.
    `FixSessions::start` builds the session list from strategies and drop copies. QuickFIX cannot add a session while running,
    so a create, change or delete restarts the acceptor, as a strategy change does. That logs out every session for a moment. The docs say so.
17. **What is sent.** An ExecutionReport (35=8) for `order_routed` (New), partial fill and fill (Trade), canceled, rejected and expired.
    Every order, any origin (API, FIX, FLATTEN, algo child, block, observed). Not `cancel_rejected`, not fees.
    A Trade report carries the values at the time of the fill from the event payload: `ExecID = execution_id` (else the global position),
    `LastQty`, `LastPx`, `CumQty`, `LeavesQty`, `AvgPx`. Other reports carry the order as it stands.
    New fields: `Account (1)` = account code, `TransactTime (60)` = trade time, `ClOrdID (11)` = the client order id.
    The parent of an algo is not sent (it has no execution). Its children are.
18. **At least once, in order, with a queue.** **call** Same design as `fix_report_queue`: a trigger on `order_event` inserts
    `(drop_copy_code, global_position)` for each enabled drop copy whose portfolios match. A sender sends the oldest rows
    and deletes a row after the message was written to a logged-on session. A restart or a drop of the line leaves the rest queued.
    Messages that were written to the socket but not read by the downstream can be lost (as for a strategy). Two answers:
    the downstream de-duplicates on `ExecID`, and `POST /drop-copy/{code}/replay {from, to}` puts every matching event of a time range back in the queue.
    A cursor on `global_position` is not used: it commits out of order and skips events.
19. **No FIX-level resend.** Sequence numbers restart at each Logon (`ResetOnLogon = Y`), as for strategies. A downstream that needs a gap fill uses the replay endpoint.
    Any message from the downstream other than admin messages gets a BusinessReject ("drop copy accepts no orders"). It never reaches the order path.
20. **Backlog is visible.** `GET /drop-copy` lists each session with `connected`, `queued` and the oldest queued time.
    A session that never logs on grows its queue. Rows are cheap, but the docs say to delete or disable an unused session.
    A disabled session stops queueing and drops its queue. **call**
21. **Admin only.** Create, change, delete and replay need admin and MFA (like strategy create). A listing needs admin.
    The password is shown once at create and stored as a hash (`strategies::hash_fix_password`).

## Approaches

| | Choice | Why not the other |
|---|---|---|
| Arrival for plain orders | stamp at acceptance, NULL if stale (chosen) | TCA only for algos: most orders unmeasured. Refuse on stale: breaks entry for a report field. |
| VWAP source | stored `built` 1m bars, computed once (chosen) | Live ticks: not kept. Lazy: bars are pruned after 30 days. |
| Statement | on demand from the replay list (chosen) | Stored snapshot: a second copy that drifts, and an audit story the OMS does not own. |
| Marks | `daily_close` only (chosen) | Live marks: the statement would change by the minute. |
| Day | UTC (chosen) | Portfolio timezone: a new setting, and sessions of 24/7 venues have no local day. |
| Drop copy role | acceptor, session rows (chosen) | Initiator: config for host and certificate, a persistent store, a second role. |
| Drop copy cursor | queue table (chosen) | Position cursor: out-of-order commits skip events. |

## Steps and release points

Plan tasks 1 to 4 ship TCA (shared CSV module, arrival price, the maths, the store and API).
Tasks 5 and 6 ship statements and exports. Tasks 7 and 8 ship the drop copy. Tasks 9 and 10 are the web pages and the docs.
Each release point works without the later ones.
