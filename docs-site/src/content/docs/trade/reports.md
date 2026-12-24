---
title: Execution quality, statements and exports
description: Slippage against arrival price and VWAP, the daily portfolio statement and CSV files for accounting.
---

The OMS reads what it has already booked and shows it in three ways:

- **Execution quality** (TCA): how good were the fills.
- **Statement**: what happened in a portfolio on one day.
- **CSV files**: the same numbers for a spreadsheet or an accounting system.

None of these changes a position or a book.

## Execution quality

TCA means transaction cost analysis. The OMS compares the average fill price of an order
with two benchmarks. Each comparison gives a number in **basis points** (bps). 1 bps is 0.01 %.

### The two benchmarks

- **Arrival price.** The market price when the order started to work.
- **VWAP.** The volume weighted average price of the market while the order was working.

### The arrival price

Every order gets an arrival price when the OMS accepts it.
The price is the mid of the quote. If the quote has no two sides, it is the last price.
A price older than 30 seconds is not used.

The OMS takes the price again in two cases:

- An order that waited for approval gets a new price when it is approved.
- A stop order gets a new price (the mid, and the quote time) when it triggers.

An exit leg of a bracket gets its price when the OMS releases it.
An algo parent keeps the arrival price of the [algo](/trade/algos/).
An algo child has no number of its own. The parent is the order.

An old order has no arrival price. The OMS does not guess one.

### The sign rule

A positive number is a **cost**. A negative number is a gain.
The rule is the same for a buy and a sell.

- A buy that fills above the benchmark is a cost.
- A sell that fills below the benchmark is a cost.

Example, buy: the arrival price is 100.00 and the average fill is 100.20.
The slippage is +20 bps (a cost).

Example, sell: the arrival price is 100.00 and the average fill is 99.90.
The slippage is +10 bps (a cost). If the average fill is 100.10, it is -10 bps (a gain).

### The VWAP

The OMS builds the VWAP from the stored one-minute bars that it built from the trade stream (`built` bars).

1. The window starts at the arrival time. For an algo it starts at the algo start time, if that is later.
2. The window ends at the last fill.
3. The OMS uses only whole minutes. A minute that began before the start, or at the end instant, is left out.
4. The price of a bar is the typical price: (high + low + close) / 3.
5. Each bar is weighted by its volume. A bar with no volume is skipped.

The VWAP needs enough data. If fewer than 80 % of the minutes in the window have a bar with volume,
there is no VWAP. The page shows the reason.

An order that is shorter than one minute uses the one-minute bar that holds it.
This is a coarse benchmark. Read it with care.

The OMS has no tick data. It cannot compute a trade by trade VWAP.
It does not use bars that came from a venue, because a venue can count volume in other units.

### When an order has no number

The OMS stores a reason in place of a number. The reasons you can see:

| Reason | Meaning |
|---|---|
| No arrival price recorded | The quote was missing or older than 30 seconds, or the order is from before this feature. |
| No valid price | The stored price is zero, negative or not a number. |
| Not enough volume data | Fewer than 80 % of the minutes have a bar with volume. |
| Instrument not found | The instrument is no longer in the database. |

An order can have one number and not the other.
Some orders are not measured at all: an algo child, an order with no fill,
and a roll parent (its legs are measured).
A fill that was reported by a co-located strategy has no order, so it has no number.

### When the OMS measures

The OMS measures an order **once**. It waits until the order is done and its last fill is 3 minutes old.
The bars are saved by then. Until then the order shows `pending`.

The row is stored and never changes. A late fill that arrives later (for example from reconciliation)
does not change it. The OMS keeps bars for one-minute data for 30 days only.
So it cannot measure an old order again.

### Totals per strategy, portfolio or order

`GET /tca` groups the orders by strategy (the default), by portfolio or by order.
A group number is the mean of the order slippage, **weighted by notional**.
The notional of an order is the average price x the filled quantity x the contract multiplier of the instrument.

- The OMS makes one row for each **currency**. It never mixes currencies.
- Each number comes with two counts: the orders in the group and the orders that have the number.
  So you can see how many orders are not measured.
- Orders are counted by the UTC day of their window.
- A portfolio with no strategy is in the group "No strategy" (`null` in JSON, an empty cell in the CSV).

The Execution quality page in the web app shows the same data. The small count under a number is the measured orders out of all orders.
The order detail shows the arrival price, the VWAP, the number of bars and both slippages.

## The statement

A statement shows one portfolio for one **UTC calendar day**, from 00:00 to 24:00 UTC.
A portfolio has no time zone, and the OMS trades all day.

- Only a **finished** day is allowed. Today and later days answer `422`.
- Amounts are in the instrument currency and are never added across currencies. A value with no stored close shows a dash and the reason.
- Open **Statements** in the web app, or call `GET /portfolios/{id}/statement?date=YYYY-MM-DD`.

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

The statement uses the same inputs as the Positions page.
It reads them in one database snapshot, so the sections always agree.

### Realized and total P&L

- **Realized P&L of the day** is the closing realized P&L minus the opening realized P&L.
  Fees that move P&L are in it.
- **Total P&L** is realized P&L plus unrealized P&L at the close, minus the same sum at the open.

The OMS prices a position with the stored daily close of the instrument.
It uses the newest close on or before the day, and not older than 7 days.
The line shows the close date and the close kind. The statement never uses live prices.
So the total P&L can differ from Day P&L on the Positions page, which uses live prices.

Example: the portfolio holds 100 shares at an average cost of 50 at the start.
The close at the start is 52. During the day it sells 40 at 55 and pays a fee of 2.
At the end it holds 60 shares. The close at the end is 54.

- Realized P&L of the day: 40 x (55 - 50) - 2 = 198.
- Unrealized at the close: 60 x (54 - 50) = 240.
- Unrealized at the open: 100 x (52 - 50) = 200.
- Total P&L: (198 + 240) - (0 + 200) = 238.

### When a line has no value

If a line is still held at the start or the end, and the OMS has no close for it, the price fields are **empty**.
The line shows the reason. The total P&L of that line is empty too. It is never 0.
The summary then has no total P&L for that currency, and counts the lines with no price.
A line that is flat at an end needs no close for that end.

### What to know

- The OMS computes the statement **on demand**. It does not store it.
  A fill that arrives late, or a trade time that is fixed, changes the statement of a past day when you load it again.
  The response has a `generated_at` time.
- The OMS is not a book of record. It is a tool to check against your own books.
- There is no cash balance and no FX. Amounts are in the currency of the instrument.
  Statements do not use the portfolio base currency (the Positions page does; see
  [Base currency](/concepts/base-currency/)).
- A statement with more than 50 000 trades or fees is refused with `422`.

## CSV files

Add `?format=csv` to get a file. Every file has one header row and plain data rows.
There are no total rows. Use the summary section for totals.
Money is a number with a separate currency column. Numbers have up to 8 decimals.
A cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return gets a leading quote mark,
so a spreadsheet does not run it as a formula.

| File | How to get it |
|---|---|
| Statement section | `GET /portfolios/{id}/statement?date=...&format=csv&section=summary` (or `positions`, `trades`, `fees`) |
| Trades for a range | `GET /portfolios/{id}/exports/trades?from=...&to=...` |
| Fees for a range | `GET /portfolios/{id}/exports/fees?from=...&to=...` |
| Execution quality | `GET /tca?format=csv` (`group`, `from`, `to`, `portfolio_id` as for JSON) |
| Allocation report | See [Block orders and allocations](/trade/allocations/) |

A range export takes `from` and `to` as UTC dates, both included.
The range can be 366 days at most, and 50 000 rows at most. A larger range answers `422` ("narrow the range").
The `section` parameter is required for a statement CSV.

### Columns

**Summary:** `currency`, `realized_pnl_day`, `total_pnl`, `unpriced_lines`, `fee_currency`, `fee`.
A currency has one row for each fee currency.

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

- A statement, a trade list and a fee list need the **view positions** permission on the portfolio.
- The TCA of one order needs view access to the order.
- The TCA summary and its CSV cover the portfolios you can view.
  A portfolio you cannot view, and one that does not exist, give the same answer.
- These are reads. They need no MFA.
- **Every CSV download is logged.** The OMS writes an audit row (`export.download`) with the user, the kind of file,
  the portfolio, the range and the number of rows. If the audit row cannot be written, there is no download.
  A JSON read writes nothing.
