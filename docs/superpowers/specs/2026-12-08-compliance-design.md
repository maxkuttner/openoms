# Pre-trade compliance: design

Linear ERO-33. Date: 2026-12-08. Base: v0.32.0.

## Intent

Some orders must not go out, and some must wait for a second person.
Risk limits (ERO-30) protect money. Compliance protects policy:
what may be traded, where, and who must agree.

## Goals

- **Restricted list:** an instrument that nobody may trade, or that only the members of chosen groups may trade.
- **Portfolio rules:** a small fixed set per portfolio: no instrument class (for example no options), no asset class, long only.
- **Four-eyes approval:** an order above a notional threshold (base currency, per portfolio) waits in `pending_approval`.
  A second person with the approve permission approves or rejects it.
- **Audit:** every compliance decision is an order event. The order detail and the blotter show it.
- **Admin and web:** admin API and screens for the three settings, an approvals queue, a blotter status, one docs page.

## Non-goals

- No rule language. No per-user limits. No FX conversion (same as ERO-30).
- No approval chains with more than one approver. No approval of an amend.
- No restricted list by venue, issuer or country. Instrument only.
- No compat shims. One user, prerelease.

## Decisions (my calls are marked **call**)

1. **One gate.** Compliance runs inside `order_entry::risk_gate`, after the risk checks pass, in the same transaction.
   Every path already calls `risk_gate` (REST, FIX acceptor, strategies, flatten, kill-flatten, rolls, stop trigger, contingency release),
   so no path needs a new call. A pure function in `crates/risk/src/compliance.rs` decides. The binary loads the facts.
2. **Three phases.** The gate takes a `Phase`:
   `Placement` (new order: may block or hold), `Trigger` (a stop fires or a bracket leg is released: may block, never holds),
   `Approval` (an approver releases a held order: may block, never holds).
   The type of the result makes a hold impossible outside `Placement`.
3. **Group = the existing `user_group`.** Groups already hold people (`user_group_member`). **call** No new "desk" concept.
   An allow-list row names groups. A person may trade the instrument if they are in any of them.
   An allow-list with no group left (a group was deleted) allows nobody.
4. **Closing is not blocked. call** A restriction or a rule that says "no new exposure" never blocks an order that only reduces
   the position (`reduces_only`: opposite side and quantity not above the net position).
   An order that flips the position through zero is not reducing. Each decision names the rule, so the history shows why.
   So no compliance block ever stops a close.
5. **Rule kinds (fixed):** `no_instrument_class:<CLASS>`, `no_asset_class:<CLASS>`, `long_only`.
   Long only counts working sells: position minus working sells minus this order must stay at or above zero.
6. **Approval threshold** is `portfolio_approval.threshold_notional` in the portfolio base currency,
   on quantity x price x contract size (the same price the risk gate uses).
   **call** If the order cannot be valued (no price, or the currency differs from the base currency) it is held. Fail closed.
7. **Held order = the order row**, status `pending_approval`. Open, held by the OMS, not at a venue. Same idea as `armed`.
   It counts as working exposure and as an open order (the `OPEN` lists get the new status).
   Cancel is local (the submitter may withdraw). Kill cancels it.
8. **Exemptions. call**
   - `Origin::Flatten` (flatten button, kill-flatten) is never held. It is closing, and the risk gate already limits it.
   - An order that only reduces the position (`reduces_only`) is never held, so exits do not wait for a second person. It still runs LONG_ONLY and the other block rules.
   - A strategy order is **blocked** (`approval_required`), not held. No human waits on a strategy.
   - An order with a bracket or OCO link over the threshold is blocked (`approval_needs_plain_order`). Holding half a group is too complex.
   - A native bracket exit leg goes out with the entry and is not checked again at trigger; the entry was checked.
   - A synthetic stop can be held. On approval it is armed, not routed.
9. **Approve rules.** Needs `orders.approve` on the portfolio (role `pm`; admin passes). The submitter never approves their own order.
   The check is in `approvals::approve` under the row lock, not only in the API.
10. **Approve = place again.** Under the row lock: status must still be `pending_approval`. Then the gate runs in phase `Approval`
    with the live price (risk, restrictions, rules). If it blocks, the order is cancelled with the reason. If it passes, the order goes to `submitted`
    and is routed (or armed, for a synthetic stop).
11. **Reject and timeout cancel the order** with a reason. Timeout is `portfolio_approval.expires_after_minutes`, default 1440 (24 h). **call**
    A loop checks once a minute.
12. **Audit.** New order events: `compliance_checked` (decision `pass` or `hold`, with the rule ids that ran),
    `approval_requested`, `approval_granted`, `approval_rejected`. A block is the existing `order_rejected` with reason `compliance:<rule id>`.
    A pass is written only when at least one rule applied. Changes to the settings write `risk_event` rows (action `compliance_edit`).
13. **Order of checks:** halt and strategy rules, then portfolio state and limits (existing), then compliance blocks, then the hold decision.
    A risk refusal keeps its current code. Compliance runs last so no existing refusal changes.
14. **Admin only** edits the three settings. **call** No `compliance.manage` role permission. Admins skip role permissions already.
15. **No admin bypass of the restricted list.** Admin skips role permissions, not compliance. A missing position counts as net 0. Long only is the one rule that counts working sells, so a close can still be refused by it.

## Approaches considered

| | Choice | Why not the other |
|---|---|---|
| Where | inside `risk_gate` (chosen) | A second call in each path: one forgotten path is a bypass. |
| Held order | the order row, new status (chosen) | A side table plus a later submit: the blotter, kill and cancel would not see it. |
| Allow-list | `user_group` (chosen) | A new desk table: a second membership list to keep in step. |
| Timeout | a loop (chosen) | Lazy expiry on read: an untouched order would never expire. |

## Release points

1. Tables, pure rules, gate with blocks (restricted list and rules). Ships alone.
2. Pending approval: status, approve, reject, timeout, kill.
3. API, web, docs.
