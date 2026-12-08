# Stop orders and contingencies: design

Linear ERO-29. Date: 2026-12-08. Base: v0.31.0.

## Intent

Let a user protect a position with a stop, and tie orders together (bracket, OCO),
on every venue. Where the venue has the order type, the venue holds it.
Where it does not, the OMS holds it and says so.

## Goals

- `stop` and `stop_limit` order types, native on IBKR TWS, Alpaca and Binance.
- Synthetic stops and trailing stops for any venue that cannot hold them.
- Bracket and OCO, with the sibling cancelled in the fill transaction.
- An Advanced section in the order ticket. The ticket shows "native" or "synthetic" before sending.
- Three steps. Each ships alone.

## Non-goals

- A synthetic stop-limit. A synthetic stop always sends a market order (user decision).
- Native trailing stops. Trailing is always synthetic.
- Amending a stop price in place. Cancel and re-enter.
- Time in force other than GTC for a synthetic stop.
- Compat shims. One user, prerelease.

## Decisions

1. **Native and synthetic stay apart.** `Manifest.native_order_types` lists what each connector holds at the venue.
   The gateway rule "anything absent must not be simulated" stays true: the gateway never simulates.
   The OMS does the synthetic path, in `src/`, never in `crates/gateway`.
2. **One decision function.** `order_entry::placement(broker_code, order_type) -> Placement` returns `Native`, `Synthetic` or `Refused`.
   Market and limit are native everywhere. Stop-limit is native or refused (no synthetic stop-limit).
   Stop and trailing are native or synthetic. Order entry, the API and the web ticket all use it.
3. **A synthetic stop is the order row itself.** Same `order_id`, new status `armed`: open, held by the OMS, not at a venue.
   At trigger the row turns into a market order (`order_type` = market) and goes through the normal route path.
   No second order, so the blotter, cancel, kill and recon keep working with the least change.
4. **State lives in the DB, not in memory.** The watcher reads `armed` rows each pass.
   A restart re-arms by reading them. Nothing to rebuild.
5. **Trigger rule.** A sell stop fires when the bid is at or below the stop price. A buy stop fires when the ask is at or above it.
   The mark must be two-sided, no older than `MAX_MARK_AGE` (30 s), and not older than the moment the stop was armed.
   Anything else holds the stop. A stale mark never fires.
6. **One trigger.** The trigger takes the row `FOR UPDATE` and moves `armed -> submitted` in one statement guarded by `status = 'armed'`.
   A second pass, or a second process, finds nothing to do.
7. **Risk twice.** At placement the stop price is the reference price. At trigger the same gate runs again
   (principal halt, portfolio state, limits), with the live price. A refusal cancels the stop with the reason on the order. It does not trade.
   A stop that only reduces a position still passes in `REDUCING`.
8. **Trailing.** `trail_amount` or `trail_percent` (exactly one). The stop price is derived from the best mark seen since arming and ratchets only in the favourable direction.
   Each ratchet is an order event, so history shows it.
9. **Kill cancels synthetic stops.** `risk_kill`'s open-order set includes `armed`. A synthetic stop has no venue id, so it cancels locally.
10. **Contingency.** `order_state.contingency` is `bracket` or `oco`. `parent_order_id` links the group.
    - Bracket: the entry is the parent. Take-profit (limit) and stop-loss (stop) are its children and are held until the entry fills.
    - OCO: two orders. The first is the anchor. The second has `parent_order_id` = the first.
    - A fill on one leg cancels its sibling in the same transaction that books the fill.
    - Where the venue has the group natively (`Manifest.native_contingencies`), the venue holds it. Otherwise the OMS links it.
12. **Armed stops count as working.** An armed protective stop is working quantity. Under `REDUCING`, a manual close of the full position may be refused until the stop is cancelled. Accepted on purpose.
11. **Roll legs keep their rule.** A leg with `contingency IS NULL` and a parent is a roll leg. It still cannot be cancelled alone.

## Approaches

| | Choice | Why not the other |
|---|---|---|
| Synthetic stop as | the order row, status `armed` (chosen) | A side table plus a child market order: two rows to keep in step, and kill, blotter and recon must learn the pair. |
| Watch | DB read each pass, woken by the mark poke (chosen) | An in-memory set: lost on restart, needs a re-arm step and can drift from the DB. |
| Sibling cancel | in the fill transaction (chosen) | After commit: a crash between the two leaves both legs live. |
| Ratchet | an event per move (chosen) | A silent column update: the history would not show why the stop moved. |

## Your calls (mark if you disagree)

- A buy stop uses the ask and a sell stop uses the bid, not the mid. It is the side you would trade on.
- Bracket children release when the entry is fully filled (or cancelled after a partial fill, sized to the filled quantity). Not on the first partial.
- On a venue-native OCO, both legs can still fill in a fast market. The OMS books both and raises an alert. It cannot undo a venue fill.
- Any fill on one leg cancels its sibling. A partial take-profit fill cancels the stop-loss, so the rest of the take-profit is not protected. Use a full-size exit when that matters.
- The poke becomes a list: the risk watcher and the stop watcher each get their own `Poke`. One `Notify` shared by two readers would lose wakeups.
- Ratchet events are written at most once per watcher pass (about 1 s) per stop.
- Plain `stop` on Binance is synthetic. Spot Binance has stop-loss-limit only, which maps to `stop_limit`.

## Steps and release points

1. Native stop and stop-limit. Ships alone: a venue without native support refuses the order with a clear message.
2. Synthetic stop and trailing. Needs step 1.
3. Bracket and OCO, OMS-linked first, then native where the venue has it.
4. Web ticket and docs page. The ticket reads `placement` from the API, so it can ship after any step and shows only what exists.
