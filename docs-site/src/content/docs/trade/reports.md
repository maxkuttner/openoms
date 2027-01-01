---
title: Execution quality, statements and exports
description: Slippage against arrival price and VWAP, the daily portfolio statement and CSV files for accounting.
---

The OMS reads what it has already booked and shows it in three ways:

- **Execution quality** (TCA) says how good the fills were.
- The **statement** says what happened in a portfolio on one day.
- **CSV files** give you the same numbers for a spreadsheet or an accounting system.

None of these changes a position or a book.

## Execution quality

TCA means transaction cost analysis. The OMS compares the average fill price of an order with two
benchmarks, and gives each comparison in **basis points** (bps). 1 bps is 0.01 %.

### The two benchmarks

- **Arrival price.** The market price when the order started to work.
- **VWAP.** The volume weighted average price of the market while the order was working.

### The arrival price

An order gets an arrival price when the OMS accepts it. The price is the mid of the quote, or the
last price if the quote doesn't have two sides. A price older than 30 seconds is not used, and the
order then has no arrival price.

The OMS takes the price again when an order that waited for approval is approved, and when a stop
order triggers. An exit leg of a bracket gets its price when the OMS releases it. An
[algo](/trade/algos/) parent keeps the algo's arrival price. An algo child has no number of its
own, because the parent is the order. Old orders have no arrival price, and the OMS doesn't guess
one.

### The sign rule

A positive number is a **cost** and a negative number is a gain, for buys and sells alike.
A buy that fills above the benchmark is a cost, and so is a sell that fills below it.

For a buy with an arrival price of 100.00 and an average fill of 100.20, the slippage is
+20 bps (a cost).

For a sell with an arrival price of 100.00 and an average fill of 99.90, the slippage is
+10 bps (a cost). An average fill of 100.10 would give -10 bps (a gain).

### The VWAP

The OMS builds the VWAP from the stored one-minute bars that it built from the trade stream
(`built` bars).

1. The window starts at the arrival time (or, for an order without one, when the order was
   created). For an algo it starts at the algo start time, if that is later.
2. The window ends at the last fill.
3. The OMS uses only whole minutes. It leaves out a minute that began before the start, and the
   minute in which the window ends.
4. The price of a bar is the typical price: (high + low + close) / 3.
5. Each bar is weighted by its volume. A bar with no volume is skipped.

If fewer than 80 % of the minutes in the window have a bar with volume, there is no VWAP, and the
page shows the reason.

If the window holds no whole minute, as for a very short order, the OMS uses the one-minute bar
that holds the start. This is a coarse benchmark, so read it with care.

The OMS has no tick data and can't compute a trade-by-trade VWAP. It doesn't use bars that came
from a venue, because a venue can count volume in other units.

### When an order has no number

The OMS stores a reason in place of a number:

| Reason | Meaning |
|---|---|
| No arrival price recorded | The quote was missing or older than 30 seconds, or the order is from before this feature. |
| No valid price | The stored price is zero, negative or not a number. |
| Not enough volume data | Fewer than 80 % of the minutes have a bar with volume. |
| Instrument not found | The instrument is no longer in the database. |

An order can have one number and not the other. Some orders aren't measured at all: an algo child,
an order with no fill, and a roll parent (its legs are measured). A fill that a co-located
strategy reported has no order, so it has no number.

### When the OMS measures

The OMS measures an order **once**, after the order is done and its last fill is 3 minutes old,
so that the bars are saved. Until then the order shows `pending`.

The stored result never changes, even if a fill arrives late (for example from reconciliation).
The OMS keeps one-minute bars for only 30 days, so it can't measure an old order again.

### Totals per strategy, portfolio or order

`GET /tca` groups the orders by strategy (the default), by portfolio or by order.
A group number is the mean of the order slippage, **weighted by notional**. The notional of an
order is the average price x the filled quantity x the instrument's contract multiplier.

- The OMS makes one row for each **currency**. It never mixes currencies.
- Each group comes with the number of orders in it and, for each benchmark, the number of orders
  that have a value, so you can see how many weren't measured.
- Orders are counted by the UTC day of their last fill. The default range is the last 30 days and
  the longest is 366 days. A request that matches more than 20 000 orders is refused.
- A portfolio with no strategy is in the group "No strategy" (`null` in JSON, an empty cell in the CSV).

The Execution quality page in the web app shows the same data. The small count next to a number is
the measured orders out of all orders. The order detail shows the arrival price, the VWAP, the
number of bars and both slippages.

## The statement

A statement shows one portfolio for one **UTC calendar day**, from 00:00 to 24:00 UTC.
A portfolio has no time zone, and the OMS trades all day.

Open **Statements** in the web app, or call `GET /portfolios/{id}/statement?date=YYYY-MM-DD`.
Only a **finished** day is allowed; today and later days answer `422`. Amounts are in the
instrument currency and are never added across currencies. A value with no stored close shows a
dash and the reason.

### What it shows

- **Summary.** For each currency: realized P&L of the day, total P&L, the number of lines with no price, and the fees by currency.
- **Positions.** One line for each instrument that the portfolio held at the start or the end of the day,
  traded, paid a fee on, or had a realized P&L change on.
  The line shows the **opening** position (at 00:00 UTC) and the **closing** position (at 24:00 UTC),
  each with quantity and average cost.
- **Trades.** One row for each fill, allocation transfer and reported fill.
  The `source` is `fill`, `allocation_in`, `allocation_out` or `reported`.
- **Fees.** One row for each fee, with its `source` and `moves_pnl`.
  `moves_pnl` is false for a fee with the effect `other`. That fee is shown, but it is not in realized P&L.

The statement uses the same inputs as the Positions page and reads them in one database snapshot,
so the sections always agree.

### Realized and total P&L

- **Realized P&L of the day** is the closing realized P&L minus the opening realized P&L.
  Fees that move P&L are in it.
- **Total P&L** is realized P&L plus unrealized P&L at the close, minus the same sum at the open.

The OMS prices a position with the instrument's newest stored daily close on or before the day in
question, as long as it is no more than 7 days older. The line shows the close date and the close
kind. The statement never uses live prices, so its total P&L can differ from Day P&L on the
Positions page, which does.

For example, the portfolio holds 100 shares at an average cost of 50 at the start, and the close
at the start is 52. During the day it sells 40 at 55 and pays a fee of 2. It holds 60 shares at
the end, and the close at the end is 54.

- Realized P&L of the day: 40 x (55 - 50) - 2 = 198.
- Unrealized at the close: 60 x (54 - 50) = 240.
- Unrealized at the open: 100 x (52 - 50) = 200.
- Total P&L: (198 + 240) - (0 + 200) = 238.

### When a line has no value

If a line is still held at the start or the end and the OMS has no close for it, the price fields
are **empty** and the line shows the reason. The total P&L of that line is empty too, never 0.
The summary then has no total P&L for that currency, and counts the lines with no price.
A line that is flat at one end needs no close for that end.

### What to know

- The OMS computes the statement **on demand** and doesn't store it. A fill that arrives late, or a
  trade time that is fixed, changes the statement of a past day when you load it again.
  The response has a `generated_at` time.
- The OMS is not a book of record. Use the statement to check against your own books.
- There is no cash balance and no FX. Amounts are in the currency of the instrument.
  Statements don't use the portfolio base currency (the Positions page does; see
  [Base currency](/concepts/base-currency/)).
- A statement with more than 50 000 trades or fees is refused with `422`.

## CSV files

Add `?format=csv` to get a file. Every file has one header row and plain data rows, with no total
rows; use the summary section for totals. Money is a number with a separate currency column.
Numbers have up to 8 decimals. A text cell that starts with `=`, `+`, `-`, `@`, a tab or a
carriage return gets a leading quote mark, so a spreadsheet doesn't run it as a formula.

| File | How to get it |
|---|---|
| Statement section | `GET /portfolios/{id}/statement?date=...&format=csv&section=summary` (or `positions`, `trades`, `fees`) |
| Trades for a range | `GET /portfolios/{id}/exports/trades?from=...&to=...` |
| Fees for a range | `GET /portfolios/{id}/exports/fees?from=...&to=...` |
| Execution quality | `GET /tca?format=csv` (`group`, `from`, `to`, `portfolio_id` as for JSON) |
| Allocation report | See [Block orders and allocations](/trade/allocations/) |

A range export takes `from` and `to` as UTC dates, both included. The range can be at most
366 days; a longer one answers `400`. It can hold at most 50 000 rows; more than that answers
`422` ("narrow the range"). The `section` parameter is required for a statement CSV.

### Columns

**Summary:** `currency`, `realized_pnl_day`, `total_pnl`, `unpriced_lines`, `fee_currency`, `fee`.
A currency has one row for each fee currency, or one row with empty fee cells if it has no fees.

**Positions:** `instrument`, `symbol`, `currency`, `open_qty`, `open_avg_cost`, `close_qty`, `close_avg_cost`,
`realized_pnl_day`, `close_px`, `close_date`, `close_kind`, `unrealized_close`, `total_pnl`, `note`.
`note` holds the reason when a price is missing.

**Trades:** `time_utc`, `portfolio`, `order_id`, `instrument`, `symbol`, `side`, `quantity`, `price`, `currency`,
`execution_id`, `venue`, `source`.

**Fees:** `time_utc`, `portfolio`, `order_id`, `instrument`, `symbol`, `fee_id`, `amount`, `currency`, `effect`.

**Execution quality, one row per group:** `group`, `currency`, `orders`, `measured_arrival`, `measured_vwap`,
`arrival_bps`, `vwap_bps`.

**Execution quality, one row per order (`group=order`):** `order_id`, `portfolio`, `strategy`, `symbol`, `side`, `qty`,
`avg_px`, `notional`, `currency`, `arrival_px`, `vwap_px`, `slippage_arrival_bps`, `slippage_vwap_bps`,
`arrival_reason`, `vwap_reason`, `last_fill_at`.

## Who can see what

A statement, a trade list and a fee list need the **view positions** permission on the portfolio.
The TCA of one order needs view access to the order. The TCA summary and its CSV cover the
portfolios you can view, and a portfolio you can't view gives the same answer as one that doesn't
exist. All of these are reads, so they need no MFA.

**Every CSV download is logged.** The OMS writes an audit row (`export.download`) with the user,
the kind of file, the portfolio, the range and the number of rows. If the audit row can't be
written, there is no download. A JSON read writes nothing.
