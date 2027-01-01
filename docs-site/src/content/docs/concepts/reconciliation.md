---
title: External orders and reconciliation
description: How OpenOMS picks up orders and fills it did not place, books them into a book, and raises breaks when it cannot.
---

You may trade from the venue's own app, another API client or a script, as well as
from the OMS. OpenOMS watches each connection for these orders and fills so that
positions stay right.

## What happens to an order the OMS did not place

Each connection has an **External orders** setting. With `adopt`, the default,
OpenOMS picks a book (portfolio) for the order:

1. **Attribution rules.** A rule matches on the venue account, the
   client-order-id prefix or both, and names a book. Rules have a priority, and
   the lower number wins.
2. **Default book.** If no rule matches, the order goes to the connection's default
   book, if one is set.
3. **Break.** If neither applies, nothing is booked and the order is raised as a
   [break](#breaks) for you to resolve.

With `break`, every external order is raised as a break and the rules aren't
consulted.

An adopted order behaves like any other order in its book: fills, fees and status
changes are booked. You can cancel it from the OMS. You cannot amend it.

## How a connection stays in sync

Several mechanisms overlap, so a message missed by one is picked up later.

- **Stream.** Real-time updates from the venue.
- **Intraday pull.** Fetches fills since a saved position, and the open orders, after
  every reconnect and on a timer. You can change the interval with **Intraday poll
  (seconds)**. A new account starts at "now", so history is not back-filled
  unexpectedly.
- **End-of-day sweep.** Runs daily at 00:15 UTC and reads back over a lookback you
  choose: 1 day, 1 week, 1 month, 1 year, 5 years or 10 years. The window is cut
  short where the venue keeps less, and the report shows the window actually
  obtained.
- **Sweep now.** The button on the connection runs the same sweep immediately, with
  the same lookback.

Fills are de-duplicated, so overlapping windows never book a fill twice.

### What each venue keeps

| Venue | History available |
| --- | --- |
| IBKR (TWS) | About 7 days of executions |
| IBKR (FIX) | No fill history; open-order snapshot only |
| OKX | 90 days |
| Bybit | 2 years |
| Hyperliquid | The 10,000 newest fills |
| Alpaca | No cap |
| Coinbase | No cap |
| Binance | Per symbol. Pairs are discovered from open orders, orders booked in the OMS, and non-zero balances |

## Observed orders

An order the OMS did not place starts as **Observed at venue**. It has no submitted
or routed step, because the OMS never sent it. Observing an order books no fills.
The fills follow, and the order keeps taking them until the booked quantity reaches
the order quantity. An observed order that the venue reports as Filled can therefore
show less booked than filled for a short time.

## Order times

Every order shows four times.

- **Placed.** The venue's create time where the venue gives one. Otherwise it is the
  time the OMS booked the order, which for an external order is when the OMS first
  saw it.
- **Trade time.** The venue's execution time of the last fill. A `~` in front means
  it is estimated: the venue sent no execution time, so the booking time is used.
- **Booked.** When the OMS recorded the order.
- **Updated.** The last change to the order.

Each fill and history row shows its venue time, and its booking time when that
differs.

Binance, Alpaca, Bybit, OKX, Coinbase and Hyperliquid report a create time. IBKR
(TWS and FIX) does not, so **Placed** for an external IBKR order shows when it was
first seen.

Orders from before trade times were added keep their old history, and their trade
time is the booking time. External orders from that period keep their old submitted
and routed history.

## Positions follow trade time

Positions and realized P&L are ordered by trade time, not by when a fill was booked.
A fill that arrives late is placed where it traded, and the position is recalculated
from that point. Fills with the same trade time are ordered by fill id, and a fee
stays with its fill.

## Breaks

A break is something the OMS saw at the venue but could not book on its own, such as
an order with no matching rule and no default book, an unknown instrument, or more
fills on an OMS order than its quantity. On the **Breaks** page, either:

- **Adopt** it into a book. The order and its fills are booked there.
- **Dismiss** it. Nothing is booked, and this can't be undone.

An unknown-instrument break can only be adopted once the instrument resolves. Until
then adopting returns an error and the break stays open.

If more fills arrive while a break is open, they are added to it, and adopting books
them too.

## Multiple accounts

Only IBKR connections support several accounts, since one login can cover more than
one. The accounts list is shown only for them. Orders are tagged with the IBKR account
they were placed on, which is what attribution rules match. An admin chooses the
account when granting the portfolio the IBKR connection.

Binance sub-accounts are not listed under one connection. A sub-account has its own
API key, and today there is one Binance connection per environment.

## IBKR setup

Set **Master API client ID** in the IB Gateway or TWS API settings to the
connection's `master_client_id` (default 0). Without it, TWS does not report orders
placed by other API clients, and the OMS never sees them. Client id 0 also sees
orders entered manually in TWS.

Upgrading from a version that used client id 1: the OMS no longer sees IBKR orders
still working under it. Cancel them and place them again, ideally before you upgrade.

## Known gaps

- On Binance, no pull finds a pair that the OMS has never seen and that was bought
  and sold back to zero while the stream was down. It leaves no open order, booked
  order or balance behind.
- A venue correction to an already-booked fill is logged as a warning. The booked
  fill is not amended.
- A trade bust (FIX) is logged as a warning and is not reversed in the books.
