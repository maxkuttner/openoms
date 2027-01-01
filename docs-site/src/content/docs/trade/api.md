---
title: API
description: Trade from your own programs with a personal API key.
---

To create a key, open **Trade → API Keys** and click **Create new key**. Give it a name and copy the
full key (`key_id.secret`) right away, because it's shown only **once**. The table lists each key's id,
never its secret. To create a key you need a session verified with two-factor sign-in (2FA) and the
"Personal API keys" grant, which users have by default.

A key acts as you, with your portfolio access and grants. It isn't asked for 2FA, and it can't open the
`/admin/*` endpoints. You can revoke it at any time from the row's **...** menu (**Revoke**), which also
needs 2FA. Programs using the key stop working at once.

Send the key as `Authorization: Bearer <key>`. These are the main endpoints:

- `POST /orders/submit` and `POST /orders/cancel` place and cancel orders. Cancelling an algo parent can answer `202` with `{"warnings": [...]}` when a child couldn't be cancelled. The parent is still cancelled.
- `GET /orders` and `GET /orders/{id}/events` return orders and their history.
- Add an `allocation` field to `POST /orders/submit` to place a [block order](/trade/allocations/).
- Add an `algo` field to `POST /orders/submit` to use an [execution algorithm](/trade/algos/) (TWAP, VWAP or POV). `GET /orders` and the order detail then include an `algo` block with the state, progress, average price, arrival price and slippage in basis points (bps).
- `GET /orders/{id}/tca` returns the [execution quality](/trade/reports/) of one order: the arrival price, VWAP and the slippage against each in bps. It can also answer `pending`, or `not_measured` with a reason. `GET /tca` returns totals per strategy, portfolio or order (`group`, `from`, `to`, `portfolio_id`, `format=csv`).
- `GET /portfolios/{id}/statement?date=YYYY-MM-DD` (`&format=csv&section=`) returns the [daily statement](/trade/reports/#the-statement). `GET /portfolios/{id}/exports/trades` and `.../exports/fees` return CSV exports. The OMS logs each CSV download.
- `POST /orders/{id}/allocations` moves fills of a done order to other portfolios.
- `GET /orders/{id}/allocation-report` (`?format=csv`) and `GET /allocations` return allocation reports.

An order looks like this:

```json
{
  "order_id": "<new UUID>",
  "client_order_id": "my-0001",
  "portfolio_id": "<portfolio>",
  "symbol": "BTCUSDT",
  "venue": "BINANCE",
  "side": "buy",
  "order_type": "limit",
  "time_in_force": "gtc",
  "limit_price": 61850,
  "quantity": 0.01
}
```

API orders pass the same pre-trade checks as orders from the web app. A rejected order answers `422`
with the reason.

The OMS records an arrival price for each accepted order, and `GET /orders/{id}/tca` shows it. An order
held for [approval](/trade/compliance/) gets it when it's approved, and a synthetic
[stop](/trade/stop-orders/) when it fires. The arrival price is empty if there was no fresh quote.

The [API reference](/api/) lists every endpoint.
