---
title: Strategies
description: Connect a strategy that sends orders over FIX, or report the fills of one that trades its venue itself.
---

A strategy is a program that trades its own portfolio. You can connect it in one of two ways:

- [Over FIX](#strategies-that-trade-over-fix): the strategy sends its orders to the OMS, which checks
  them and sends them to the venue.
- [Reported over HTTP](#reported-strategies): the strategy trades its venue itself and tells the OMS
  about its fills afterwards.

## Strategies that trade over FIX

The strategy logs on to the OMS with FIX 4.4 over TLS. The OMS is the acceptor, and it needs
[`[fix_acceptor]`](/configuration/reference/#fix_acceptor) configured. The OMS doesn't check the
client's IP address, so restrict access to the port with a firewall.

The strategy owns its portfolio: only the strategy can place orders in it. Closing orders from flatten
and kill are the exception, and they're placed in the strategy's name.

### Set one up

An admin does this, with 2FA, on **Admin → Trading → Strategies**:

1. Create the strategy with a code, name, portfolio, responsible user, `SenderCompID` and `TargetCompID`.
   Use the values the strategy will send. `TargetCompID` is `OMS` by default.
2. Open **Connections** and choose the account to use at each broker (one per broker).
3. Choose **Reset password**. This shows the FIX password, only once.
4. Click **Restart FIX acceptor** so that it picks up the new session. Do the same after changing CompIDs.
   A restart logs every FIX session out, which cancels the strategies' open orders.

The strategy sends the password in tag `554` of its Logon. Each strategy can have one session at a time.
Sequence numbers restart at every Logon, and there's no FIX resend. The OMS sends the execution reports
the strategy missed while disconnected when it next logs on.

### Messages

| Message | Use |
|---|---|
| NewOrderSingle (`D`) | Place an order. |
| OrderCancelRequest (`F`) | Cancel the order named by `OrigClOrdID` (41). |
| OrderStatusRequest (`H`) | Ask for the state of an order. |
| SecurityListRequest (`x`) | List what the strategy can trade. |

There's no cancel/replace. A new order needs `ClOrdID` (11), `Symbol` (55, the broker's symbol),
`ExDestination` (100, the broker code), `Side` (54, buy or sell), `OrderQty` (38) and `OrdType` (40,
market or limit). A limit order needs `Price` (44). `TimeInForce` (59) can be Day, GTC or IOC, and is Day
if you leave it out. A `ClOrdID` can't be reused.

### Limits and disconnects

Strategy orders pass the same risk and compliance checks as other orders. On the strategy you can also
set a maximum order quantity and notional, a maximum position quantity and notional, a price band in
percent and a maximum number of orders per second. A limit price further than the price band from the
mid price is refused. A per-instrument risk limit overrides the strategy's quantity and notional limits.
The strategy's notional limits are meant for USD and USD-like quotes. For another quote currency the
order is refused unless the instrument has its own notional limit, except on venues where the OMS skips
the check.

Where a data feed covers the instrument, the OMS needs a recent price to check an order, and refuses the
order if none arrives within 2 seconds. Some venues are exempt.

**When the FIX session ends, the OMS cancels the strategy's open orders.** It does the same when the
OMS restarts. Closing orders from a flatten stay.

### Stop a strategy

The row menu on the admin page has these actions:

- **Kill** halts the strategy, cancels its open orders, logs it out and refuses its API keys.
- **Flatten** does the same, except that it leaves the strategy in Reducing, and then closes its
  positions with limit orders at the edge of the price band. Without a price band, no closing order is sent.
- **Enable** makes a killed or flattened strategy active again. It needs an active responsible user.

The [kill switch](/trade/risk-and-kill/) halts portfolios and is a separate control.

## Reported strategies

A reported strategy runs outside the OMS, and you still see its positions and P&L. It trades at its
venue on its own and sends the OMS its fills afterwards. The OMS books them into the strategy's
portfolio. The cockpit labels these strategies **self-managed / unverified**:

- The OMS trusts the reports. It doesn't check them against the venue.
- The OMS can't stop the strategy. That's your job, and you can't use kill flatten to close its positions.
- The cockpit shows a strategy as stale if it has never reported, or if no batch has arrived within its
  stale threshold. The default threshold is 300 seconds, and the owner or an admin can change it.

### Manage

Manage strategies on **Trade → Strategies**:

- **Create** makes the strategy, its portfolio and a private group, and shows the
  reporting token **once**. You need the strategies grant and 2FA.
- **Rotate** issues a new token. The old one keeps working for 24 hours. Only one old token is
  kept this way, so rotating again revokes it.
- **Revoke** stops all of the strategy's tokens at once.
- **Archive** revokes the tokens, closes the portfolio and hides the strategy. Its fills, batches
  and portfolio are kept. Strategies are never deleted, and an archived one can't be rotated.

Rotate, revoke and archive are for the owner or an admin. They need 2FA and the
"Rotate and revoke strategy tokens" grant, which users have by default.

### Report fills

Send fills in batches of up to 500, using the strategy's token:

```sh
curl -sS -X POST https://oms.example/api/v1/strategies/my-strat/fills \
  -H "Authorization: Bearer <token>" -H "Content-Type: application/json" \
  -d '{
    "schema_version": 1, "batch_id": "b-0001", "sequence": 1,
    "fills": [{
      "venue": "BINANCE", "account_ref": "main", "exec_id": "123456789",
      "symbol": "BTCUSDT", "side": "BUY", "qty": 0.01, "price": 97000.5,
      "fee": 0.97, "fee_asset": "USDT", "trade_time": "2026-11-23T10:14:59Z"
    }]
  }'
```

- `batch_id`: if you send the same one again, you get the stored result and nothing is booked twice.
- `sequence` (optional): count up by one with each batch. The response flags `sequence_gap` when a batch
  doesn't follow the highest earlier one.
- `venue`, `account_ref` and `exec_id` together identify a fill. `venue` is the broker code, and
  `symbol` is the venue's own symbol.
- `side` is `BUY` or `SELL`, `qty` and `price` must be above 0, and `trade_time` is RFC 3339.
- `fee` can't be negative and needs `fee_asset`. `client_order_id` is optional.

The response has one outcome per fill: `booked`, `duplicate`, or `break` with a `break_id`. A break is
a fill the OMS couldn't book. A bad fill doesn't reject the rest of the batch.

The whole request can fail with one of these:

| Status | Cause |
|---|---|
| `400` | Bad JSON or schema version. |
| `401` | Bad, expired or revoked token, or the strategy isn't active. |
| `403` | The token belongs to another strategy. |
| `413` | More than 500 fills. |
| `415` | Wrong content type. |
| `422` | A field is missing or invalid. |
| `429` | Rate limit: 20 batches per second, with bursts of 40. |

To check the token and setup when your strategy starts, call
`GET /api/v1/strategies/{code}/config` with the same token.

### Breaks

An admin finds the fills that couldn't be booked on the **Breaks** page
(**Admin → Reconciliation → Breaks**), with source `REPORTED`:

- `UNKNOWN_INSTRUMENT`: **adopt** the break by picking the instrument. By default this also maps the
  symbol, so later fills book directly.
- `INVALID_FILL`: dismiss it, then send the corrected fill in a new batch. Nothing was booked, so it can
  keep its `exec_id`.
- `CONFLICTING_DUPLICATE`: a fill arrived with the identity of an earlier one but different details. The
  first fill stays booked. Dismiss the break. If you send the second one with a new `exec_id`, it's
  booked in addition to the first.
