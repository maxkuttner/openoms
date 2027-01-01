---
title: Running as a service
description: Keep the OMS running across logouts, crashes and reboots with systemd.
---

`oms` runs in the foreground and logs to stderr. On Linux, let systemd keep it running.
There is no installer for this yet, so you write one small unit file.

## As your user

No root needed. The config is the one `oms init` wrote, in `~/.config/oms/`.

Create `~/.config/systemd/user/oms.service`:

```ini
[Unit]
Description=OpenOMS
After=network-online.target

[Service]
WorkingDirectory=%h/.config/oms
ExecStart=%h/.local/bin/oms
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

`%h` is your home directory. `WorkingDirectory` puts the server next to its `oms.toml`
and `.env`.

Start it now and at every boot:

```sh
systemctl --user daemon-reload
systemctl --user enable --now oms
loginctl enable-linger "$USER"   # keep it running when you are logged out
```

Follow the logs and check the status:

```sh
journalctl --user -u oms -f
systemctl --user status oms
```

If the process fails, systemd starts it again after five seconds.

## As a system service

For a machine-wide install, run it as a dedicated user with the config in
`/etc/oms/oms.toml` ([config file locations](/configuration/file-locations/)):

```ini
[Unit]
Description=OpenOMS
After=network-online.target postgresql.service

[Service]
User=oms
WorkingDirectory=/etc/oms
ExecStart=/usr/local/bin/oms
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Save it as `/etc/systemd/system/oms.service`, then
`sudo systemctl daemon-reload && sudo systemctl enable --now oms`.

## Is it running?

`oms status` shows what runs on this machine and where: the OMS and the addresses
of its web app, then Postgres, the login provider, Kafka and each
broker stream.

```sh
oms status
```

```
config          /home/you/.config/oms/oms.toml

OMS             up              http://localhost:3001
  UI                            http://localhost:3001/app/
Postgres        up              localhost:5432/ods
Login (OIDC)    up              http://localhost:8090/realms/oms
Kafka           not configured
Broker streams
  ALPACA        live            PAPER execution
  BINANCE       down            SPOT feed                            connection reset
```

It reads the same `oms.toml` and environment as the server, so run it as the same
user. Postgres, the login provider and Kafka are checked even when the OMS is down,
but the broker streams come from the running OMS. It exits 1 when anything configured
is down, so a script or health check can use it.

## Background jobs

The OMS runs recurring loops in the background. The **Jobs** page in the web app,
which only an admin can open, lists them in two tabs. **Scheduled** has one line for
each loop with its last run, next run and status (running, ok, failed, stale or never
run). Stale and failed jobs come first. Click a line to open its description, schedule
and recent runs in a side panel. **One-off** lists the jobs you start yourself, such
as an import.

The page is read only. There is no "Run now".

There are 19 loops, each listed once it has started. The key is the job's name in the
API and the run history. `order_recon` starts when the first reconciler starts.
`ibkr_instrument_refresh` is always listed. Without a live IBKR_TWS session at 06:00 it
tries again every 10 minutes for up to 2 hours, then records a failed run. Times are UTC.

| Job | Key | Schedule | What it does |
|---|---|---|---|
| Stop watch | `stop_watch` | on event, at least every 30 s | Fires armed synthetic stops when the mark crosses them. |
| Daily loss watch | `risk_watch` | on event, at least every 30 s | Checks the daily loss limit of each portfolio. |
| Allocation | `allocation_finalize` | on event, at least every 5 s | Splits filled block orders over their allocation plans. |
| Algo scheduler | `algo_scheduler` | on event, at least every 5 s | Sends the next child orders of running algos. |
| OCO and bracket sweep | `contingency_sweep` | every 30 s | Cancels orphaned OCO and bracket legs and sends released legs. |
| Approval expiry | `approval_expiry` | every 60 s | Times out held orders that nobody approved in time. |
| Execution quality | `tca_sweep` | every 60 s | Measures the execution cost of finished orders. |
| Official closes | `closes` | every 60 s | Fetches the official close of held instruments. |
| Data entitlements | `data_plan_flush` | every 5 s | Writes the data entitlements the feeds reported. |
| Order reconciliation | `order_recon` | on event | Compares the open orders of a venue with the OMS after a reconnect and on a timer. |
| Session cleanup | `session_sweep` | every 1 h | Deletes browser sessions past their absolute cap. |
| Bar cleanup | `bar_prune` | every 1 h | Deletes old minute and hour bars. |
| Instrument expiry | `expiry` | every 1 h | Recomputes instrument expiry and marks expired contracts. |
| Data plan detection | `data_plan_detect` | every 24 h | Detects the market data plan of each connection set to auto. |
| Futures contracts | `futures_sync` | every 24 h | Pulls the listed contracts of each future root. |
| Contract refresh | `contract_refresh` | daily 02:00 | Reloads the contract lists of viewed or held underlyings. |
| Job run cleanup | `job_run_prune` | daily 03:30 | Deletes job runs past the newest 200 of each job. |
| IBKR instrument refresh | `ibkr_instrument_refresh` | daily 06:00 | Re-resolves imported IBKR instruments while a TWS session is live. |
| End-of-day executions | `eod_sweep` | daily 00:15 | Pulls missed executions of each connection and books them. |

Long-running streams are not jobs. The order engine, market data, FIX sessions and the Kafka
outbox run all the time and have no passes. Use `oms status` and the connection
status pages for them.

### Stale jobs

A job is **stale** when its loop is dead or hung.

- An interval job is stale when no pass has ended within 3 periods. The limit is
  never less than 60 s.
- A daily job is stale when its run is more than 1 hour late.
- An event job (`order_recon`) is never stale. For a dead venue session, use the
  connection status pages.

If a job is stale, read the log, then restart the service. After a restart an
interval job gets a new grace period.

### Idle passes and run history

A quiet loop checks often and finds nothing to do. For jobs that run more than once an
hour, these idle passes are counted and not stored, so the page shows the last run that
did something, with the count of idle passes since then. Jobs that run hourly or less
often store an idle pass as a run too. Repeated passes with the same status within 60 s
are merged into one run, shown as "+N similar passes". Runs of an event job are never
merged.

The OMS keeps the last 200 runs of each job. `job_run_prune` deletes the older
ones each day.

A panic in `approval_expiry`, `risk_watch`, `stop_watch`, `tca_sweep`,
`algo_scheduler` or `allocation_finalize` is recorded as a failed run, and the
loop is restarted. In the other loops a panic stops the loop, and the job shows as
stale once it misses its schedule.

The live state of the jobs is held in the memory of one OMS process. After a restart
the list starts empty and fills as each loop reports. The stored runs stay in the
database.

### API

Both routes are admin only. They are in the OpenAPI file.

- `GET /admin/jobs/scheduled` lists the jobs with their state and last run.
- `GET /admin/jobs/scheduled/{name}/runs` lists the stored runs of one job.

## Kafka events

The **Published (Kafka)** tab on the Events page shows what the OMS sent to
Kafka. Only an admin can open it. It has three parts.

- The **endpoint panel** shows the brokers, the client id, the security mode, the
  outbox backlog, the last send and the last error. It lists each topic with its
  number of partitions and its low and high offsets, summed over the partitions.
- The **messages** list shows the newest messages first, with the time, topic, key,
  offset and payload. Click a row to see the headers and the whole payload. Large
  payloads and headers are cut.
- The **pending** group shows messages that are stored but not yet sent. They come
  from the outbox tables in the database, not from Kafka.

The tab reads again every 30 s. It stops while the browser tab is hidden.

### The read is read only

The OMS reads the topics with a manual partition assignment. It uses a new
throwaway group id, `oms-events-reader-<uuid>`, for each read. It never commits
an offset and never contacts the group coordinator, so a read creates no
consumer group and moves no offset.

- Each partition gives its newest 200 messages by default, and at most 1000.
- The list shows 200 rows by default, and at most 1000.
- A read stops after 4 s and returns what it has. The whole request stops after 5 s.
- At most 2 reads run at once. A third gets a normal answer that says
  "busy, try again". Try again after a moment.

### Limits

- You see history only as far back as the topic keeps it (its retention).
- The filters (topic, key, text, time) work on the window that was read. They don't
  search all history. To look further back, call the API with a higher `per_partition`.
- If the broker enforces ACLs, the OMS, which connects without authentication, needs
  Describe and Read on the topics.

### Security

The OMS has no TLS or SASL setting for Kafka today, and the panel says `plaintext`.
The OMS holds no Kafka credentials, so none can be shown.

### Not configured

Without `KAFKA_BROKER` the tab says "Not configured". Set `KAFKA_BROKER` and
`KAFKA_TOPIC` and restart the service. See the
[configuration reference](/configuration/reference/).

### API

Both routes are admin only.

- `GET /admin/events/kafka` lists messages and pending messages. Query:
  `topic`, `key`, `q`, `since` (RFC 3339), `limit` and `per_partition`.
- `GET /admin/events/kafka/endpoint` returns the endpoint health.

A fault, such as an unreachable broker, gives status 200 with the text in
`errors` (list) or in `error` with `reachable: false` (endpoint). Only a bad
query gives 400.

## After an update

`oms update` replaces the binary but leaves the running process alone. Apply the
database migrations, then restart:

```sh
oms database migrate
systemctl --user restart oms
```

The migration connects as the Postgres superuser. [Updating](/operations/updating/)
explains where to find that password.

## Docker

You don't need systemd for a Docker install. Each release publishes an image,
`ghcr.io/maxkuttner/openoms`, and a `compose.yaml` that restarts the containers unless you
stop them. See [Installation](/getting-started/installation/).
