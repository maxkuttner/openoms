---
title: API
description: Trade programmatically with a personal API key.
---

Open **Trade → API Keys** and click **Create new key**. Name it, then copy the full key
(`key_id.secret`): it is shown **once**. The table lists each key's id, never its secret.
A key acts as you, with your portfolio access; revoke it there (trash icon) at any time.
The **User ID** badge next to the title is your user code.

Send it as `Authorization: Bearer <key>`:

- `POST /orders/submit`, `POST /orders/cancel`: place and cancel. A cancel of an algo parent can answer `202` with `{"warnings": [...]}` when a child could not be cancelled; the parent is cancelled.
- `GET /orders`, `GET /orders/{id}/events`: orders and their history.
- Add an `allocation` field to `POST /orders/submit` to place a [block order](/trade/allocations/).
- Add an `algo` field to `POST /orders/submit` to place an [execution algorithm](/trade/algos/) (TWAP, VWAP or POV). `GET /orders` and the order detail then return an `algo` block with the state, progress, average price, arrival price and slippage in bps.
- `GET /orders/{id}/tca`: the [execution quality](/trade/reports/) of one order: arrival price, VWAP and both slippages in bps, or `pending`, or `not_measured` with a reason. `GET /tca`: the totals per strategy, portfolio or order (`group`, `from`, `to`, `portfolio_id`, `format=csv`).
- `GET /portfolios/{id}/statement?date=YYYY-MM-DD` (`&format=csv&section=`), `GET /portfolios/{id}/exports/trades` and `.../exports/fees`: the [daily statement](/trade/reports/#the-statement) and the CSV exports. Each CSV download is logged.
- `POST /orders/{id}/allocations`: move the fills of a done order to other portfolios.
- `GET /orders/{id}/allocation-report` (`?format=csv`) and `GET /allocations`: the allocation report.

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

Orders pass the same pre-trade checks as the web app; a rejection answers `422` with the
reason. Every order gets an arrival price when it is accepted. `GET /orders/{id}/tca` shows it. It is empty when the quote was stale.

Every endpoint is in the [API reference](/api/).
