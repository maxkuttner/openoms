---
title: FIX drop copy
description: Send a copy of every execution to your own system over FIX.
---

A **drop copy** gives a downstream system, for example a risk system or an auditor,
a copy of every execution of the portfolios it may see. The downstream only receives.
It cannot send orders.

The OMS is the FIX **acceptor**. The downstream is the **initiator** and logs on to the OMS.
The drop copy uses the same acceptor as the [strategy](/trade/strategies/) sessions: the same port and the same certificate.
Set `[fix_acceptor]` in the [configuration](/configuration/reference/#fix_acceptor). If the acceptor is not set, no drop copy runs.

## What the downstream receives

The OMS sends an ExecutionReport (`35=8`) for each of these events:

| Event | ExecType (150) |
|---|---|
| The order is accepted by the venue | New (`0`) |
| A partial fill or a fill | Trade (`F`) |
| The order is canceled | Canceled (`4`) |
| The order is rejected | Rejected (`8`) |
| The order expires | Expired (`C`) |

It sends these for **every order** of the portfolios, from any source: API, FIX, Flatten, algo children, block orders and observed orders.
The parent of an algo has no execution. The OMS sends its children.

A report has these tags:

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

A Trade report carries the values **at the time of the fill**.
`CumQty`, `AvgPx` and `LastQty` are those of that fill, not those of the order as it is now.
Other reports carry the order as it stands.

The OMS does **not** send: fees, positions, alerts or a rejected cancel.
It does not accept orders. If the downstream sends anything other than an admin message,
the OMS answers with a BusinessReject (`35=j`, "drop copy accepts no orders") and the message goes no further.

## Create a session

Creating a session needs an **admin** and MFA.

```
POST /admin/drop-copy
{
  "code": "auditor",
  "sender_comp_id": "AUDITOR",
  "target_comp_id": "OMS",
  "portfolio_ids": ["<portfolio>"]
}
```

- `code` is the name of the session in the OMS.
- `sender_comp_id` and `target_comp_id` are the CompIDs **as the downstream sends them**.
  Each is 1 to 32 characters: letters, digits, `_`, `-` or `.`.
- `portfolio_ids` limits the session to these portfolios. Leave it out to send every portfolio. A list cannot be empty.

The pair of CompIDs must be new. It cannot be the pair of another drop copy or of a strategy session.
The OMS answers `409` when it is not.

The answer has a **password**. It has 32 characters and the OMS shows it **once**.
The OMS stores only a hash. If the password is lost, delete the session and create it again.

The downstream sends the password in `Password (554)` of the Logon.
The OMS checks the CompID pair, the password and that the session is enabled.
Only one logon for each session can be open.

The OMS does not check the client IP address. Restrict access with a firewall.

## Restart of the acceptor

QuickFIX cannot add a session while it runs.
When you create, delete or change the `enabled` flag of a session, the OMS **restarts the acceptor**.
Every FIX session, including strategy sessions, is logged out for a moment and logs on again.
The answer has `sessions_logged_out`. A change of the portfolio list does not restart it.

Use `PATCH /admin/drop-copy/{code}` to change a session and `DELETE /admin/drop-copy/{code}` to remove it.

## TLS and the port

The acceptor accepts TLS only. The downstream connects to the `port` of `[fix_acceptor]`
and must trust the certificate that the OMS presents.
The protocol is FIX 4.4.

## Delivery

- **At least once.** The OMS puts every report in a queue when the event is booked.
  A sender sends them and deletes a row only after the session took the message and is still logged on.
  If the line drops or the OMS restarts, the rest stays in the queue and goes out at the next logon.
  A resend after a reconnect can repeat a message: use `ExecID` (17) to drop duplicates.
- **In position order.** The OMS sends the reports of a session in the order of their position in the event log. Across orders, a message can arrive slightly out of booking order.
- **Duplicates are possible.** A message that was written to the socket may not reach the downstream.
  A report can also be sent again. The downstream must **de-duplicate on `ExecID`**.
- **Sequence numbers restart at each Logon** (`ResetOnLogon=Y`). There is no FIX resend.
  Do not ask for a resend. Use the replay call.
- **A session that never logs on** collects a queue. Delete or disable a session that you do not use.

### Backlog

`GET /admin/drop-copy` lists the sessions with `connected`, `queued` (the reports that wait)
and `oldest_queued_at`. When a downstream logs on, it first receives the backlog.

### Replay

To send a time range again, call:

```
POST /admin/drop-copy/{code}/replay
{ "from": "2026-12-01T00:00:00Z", "to": "2026-12-02T00:00:00Z" }
```

The OMS puts every execution of the session portfolios, with a trade time in `[from, to)`, back in the queue.
It sends them if the session is logged on. The answer is the number of reports queued.
The range can hold 100 000 reports at most (`422` above). A disabled session answers `409`.
A report that is already in the queue is not added twice. The downstream de-duplicates on `ExecID`.

### A disabled session

A session with `enabled: false` gets nothing. The OMS deletes its queue and does not queue new reports.
It does not accept a logon for it. A session that you enable again starts with an empty queue. Then use replay for the time that it missed.

## Settings for the downstream

This is a QuickFIX initiator for the session above. Put the password in the Logon
(`Password` for QuickFIX/J, `554` for others).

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

Replace the host and the port with the values of your OMS.
Adjust the TLS keys for your engine. The names differ between engines.
