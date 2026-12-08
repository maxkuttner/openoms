# Account risk limits and kill switch (ERO-30)

## Intent

Today risk is per (portfolio, instrument) and the kill switch is per strategy.
A desk needs one lever per portfolio and one big red button per person.
This adds a portfolio trading state, portfolio limits, and a scoped kill switch.

## Goals

- A portfolio has a trading state (`Active`, `Reducing`, `Halted`). Every order checks it, manual or strategy.
  The strictest of strategy, portfolio and instrument state wins.
- Portfolio limits, all optional: `max_daily_loss`, `max_gross_exposure`, `max_net_exposure`, `max_open_orders`.
- Daily loss is checked on new marks and new fills, not only when an order arrives.
- Kill switch with three scopes: trader (own orders), pm (managed portfolios), admin (everything).
  Optional flatten. Every kill and resume is logged with who did it.
- Resume is manual, by someone with the same or a wider scope.
- Web: red Kill button with a confirm dialog, a Resume control, limits editable in Admin.

## Non-goals

- No FX conversion. Limits apply in the portfolio's base currency only.
- No new instrument-level limits. No rate limits.
- Strategy FIX sessions are NOT logged out by this kill.
- No auto-resume. No compat shims.

## Decisions

- Pure checks live in `crates/risk` (no I/O). The binary loads data and applies the result.
- Portfolio state is a column on `portfolio`. Portfolio limits are a new table `portfolio_limit` (one row per portfolio).
- A trader kill halts the person, not a portfolio. Table `principal_halt` holds one row per halted person.
- `risk_event` is the audit log for kill, resume and limit trips.
- Daily loss uses the dashboard Day P&L (`positions::totals`, qty x (price - previous close)) for the base currency.
- Daily-loss breach sets `Reducing` by default, `Halted` if the limit row says so. An alert `DAILY_LOSS` is raised once per portfolio per UTC day.
- Exposure and open-order checks run before the order. Working orders count.
  An order that does not raise gross exposure is never refused by an exposure limit.
- Kill with flatten: set Reducing, cancel open orders, send flatten orders, then set Halted.
- A halted person may still send a Flatten order (it only reduces). Every other order is refused (`principal_halted`).
- Resume rights: admin any; pm for portfolios they manage (not an admin-scope kill); a trader only their own halt.

## Approaches considered

1. **Per-portfolio state plus a watcher task (chosen).** Simple, one place for the state, the watcher is small and testable.
2. Compute daily loss inside the order check only. Rejected: a losing position with no new orders never trips.
3. Reuse the strategy kill for all scopes. Rejected: it logs sessions out and works per strategy code.
4. Store kill state only in memory. Rejected: a restart would lose the halt.

## Open points (my calls, change if you disagree)

- Dashboard Day P&L has no "realized today" term. Daily loss uses it as is. Add realized-since-midnight later if wanted.
- Trader kill cannot flatten (positions belong to portfolios). Flatten is for pm and admin scopes.
- After a manual resume of a daily-loss trip, the limit is waived until the next UTC midnight. Else it would trip again at once.
- Portfolios without a base currency skip daily-loss and exposure limits and show a warning in Admin.
- An exposure limit with an unpriced position refuses orders that raise exposure (code `no_price_for_exposure`).
