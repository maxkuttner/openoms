---
title: FIX drop copy
description: Send a copy of every execution to your own system over FIX.
---

A drop copy gives a downstream system, such as a risk system or an auditor, a copy of every
execution in the portfolios it's allowed to see. The downstream only receives. It can't send
orders.

The OMS is the FIX acceptor, and the downstream is the initiator that logs on to it.
Drop copy uses the same acceptor as the [strategy](/trade/strategies/) sessions, with the same
port and certificate. Configure it under `[fix_acceptor]` in the
[configuration](/configuration/reference/#fix_acceptor). Without it, no drop copy runs.

## What the downstream receives

The OMS sends an ExecutionReport (`35=8`) for each of these events:

| Event | ExecType (150) |
|---|---|
| The order is accepted by the venue | New (`0`) |
| A partial fill or a fill | Trade (`F`) |
| The order is canceled | Canceled (`4`) |
| The order is rejected | Rejected (`8`) |
| The order expires | Expired (`C`) |

Reports cover every order in the session's portfolios, whatever its source: API, FIX, Flatten,
algo child orders, block orders and observed orders. An algo's parent order has no executions of
its own, so you see its child orders.

Each report has these tags:

| Tag | Content |
|---|---|
| 11 ClOrdID | The FIX client order id if there is one, else the client order id |
| 37 OrderID | The order id |
| 17 ExecID | The execution id of the fill. Other events, and fills with no id, use the position of the event in the event log |
| 150, 39 | ExecType and OrdStatus |
| 55 Symbol | The broker symbol, else the instrument id |
| 54 Side, 38 OrderQty | Side and quantity |
| 14 CumQty, 151 LeavesQty, 6 AvgPx | The quantities and the average price |
| 32 LastQty, 31 LastPx | Only on a Trade report |
| 1 Account | The account code |
| 60 TransactTime | The trade time, in UTC |
| 58 Text | The reason, when there is one |

In a Trade report, `CumQty`, `LeavesQty`, `AvgPx` and `LastQty` are the values at the time of
that fill. Other reports show the order as it stands when the report is sent.

The OMS doesn't send fees, positions, alerts or rejected cancels, and it accepts no orders.
If the downstream sends an order, cancel, status request or security list request, the OMS
answers with a BusinessMessageReject (`35=j`, "drop copy accepts no orders") and does nothing
else with it.

## Create a session

Creating a session takes an admin with MFA.

```
POST /admin/drop-copy
{
  "code": "auditor",
  "sender_comp_id": "AUDITOR",
  "target_comp_id": "OMS",
  "portfolio_ids": ["<portfolio>"]
}
```

- `code` is the session's name in the OMS.
- `sender_comp_id` and `target_comp_id` are the CompIDs as the downstream sends them.
- `code` and both CompIDs are 1 to 32 characters: letters, digits, `_`, `-` or `.`.
- `portfolio_ids` limits the session to these portfolios. Leave it out to send every portfolio.
  The list can't be empty.

The code and the CompID pair must be unused. The pair can't belong to another drop copy or to a
strategy session. Otherwise the OMS answers `409`.

The response contains a 32-character password, which the OMS shows only once because it stores
just a hash. If you lose it, delete the session and create it again.

The downstream sends the password in `Password (554)` of the Logon. The OMS checks the CompID
pair, the password and that the session is enabled. Each session allows one logon at a time.

:::caution
The OMS doesn't check the client's IP address. Restrict access to the port with a firewall.
:::

## Restart of the acceptor

QuickFIX can't add a session while it's running. So when you create or delete a session, or
change its `enabled` flag, the OMS restarts the acceptor. Every FIX session, strategy sessions
included, is logged out briefly and logs on again. The response reports how many in
`sessions_logged_out`. Changing only the portfolio list doesn't restart the acceptor.

Use `PATCH /admin/drop-copy/{code}` to change a session and `DELETE /admin/drop-copy/{code}` to
remove it. If you narrow a session's portfolio list, queued reports for the removed portfolios
are dropped.

## TLS and the port

The protocol is FIX 4.4, and the acceptor accepts TLS connections only. The downstream
connects to the `port` of `[fix_acceptor]` and must trust the certificate the OMS presents.

## Delivery

Delivery is at least once. The OMS queues each report when the event is booked, and removes it
from the queue only after the session has taken the message and is still logged on. If the
connection drops or the OMS restarts, the remaining reports stay queued and go out at the next
logon.

This means the downstream can receive the same report twice, and it must de-duplicate on
`ExecID` (17). A message written to the socket can also fail to arrive, in which case you replay
the time range.

- A session's reports are sent in the order of their position in the event log. Across
  different orders, a message can arrive slightly out of booking order.
- Sequence numbers restart at each Logon (`ResetOnLogon=Y`). There is no FIX resend, so don't
  request one. Use the replay call.
- A session that never logs on keeps collecting a queue. Delete or disable sessions you don't use.

### Backlog

`GET /admin/drop-copy` lists the sessions with `connected`, `queued` (reports waiting) and
`oldest_queued_at`. When a downstream logs on, it receives the backlog first.

### Replay

To send a time range again, call:

```
POST /admin/drop-copy/{code}/replay
{ "from": "2026-12-01T00:00:00Z", "to": "2026-12-02T00:00:00Z" }
```

The OMS queues every execution in the session's portfolios with a trade time in `[from, to)`
again, and sends them if the session is logged on. Reports that are still queued aren't added
twice. The response gives the number of reports added to the queue.

A range can match at most 100,000 reports. A larger one gets `422`, and a disabled session
gets `409`.

### A disabled session

A session with `enabled: false` receives nothing and can't log on. The OMS deletes its queue and
queues no new reports. When you enable it again, it starts with an empty queue, so use replay
for the time it missed.

## Settings for the downstream

This configuration sets up a QuickFIX initiator for the session above. Send the password with
the Logon (the `Password` setting in QuickFIX/J, tag `554` in other engines).

```ini
[DEFAULT]
ConnectionType=initiator
BeginString=FIX.4.4
HeartBtInt=30
ReconnectInterval=5
ResetOnLogon=Y
UseDataDictionary=N
SocketUseSSL=Y

[SESSION]
SenderCompID=AUDITOR
TargetCompID=OMS
SocketConnectHost=oms.example.com
SocketConnectPort=5001
```

Replace the host and port with your OMS's values. TLS setting names differ between engines, so
adjust them for yours.
