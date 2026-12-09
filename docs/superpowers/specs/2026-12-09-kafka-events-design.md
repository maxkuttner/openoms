# Kafka events: design

Linear ERO-36 "Show Kafka events". Date: 2026-12-09. Base: v0.38.0 (branch `feat/kafka-events`).

## Intent

The Events page has a "Published (Kafka)" tab. It shows three made-up rows (`sampleEvents` in `sampleFeeds.ts`, "Sample data" badge).
The OMS really publishes order events, fills, position changes and alerts to Kafka through the outbox bridge (`src/kafka_outbox.rs`).
An operator cannot see what was published, whether Kafka is reachable, or how many events wait. The tab must show the real topics.

Approved scope: read the newest messages of the four OMS topics, show the endpoint and its health, show the unsent outbox rows.
Read only, admin only. The "Message bus" tab stays sample data (a different feature).

## What exists today

- **Config.** `KafkaConfig::from_env` (`src/kafka.rs`) reads `KAFKA_BROKER`, `KAFKA_TOPIC` (orders, required), `KAFKA_FILLS_TOPIC`,
  `KAFKA_POSITIONS_TOPIC`, `KAFKA_ALERTS_TOPIC` (defaults `oms.fills`, `oms.positions`, `oms.alerts`), `KAFKA_CLIENT_ID` (default `rust-oms`).
  Not configured: `serve` logs it and keeps `kafka_setup = None` (`main.rs` L1480). Nothing else keeps the config.
- **Producer.** `KafkaClient::new` sets only `bootstrap.servers`, `client.id`, `retries`, `acks`, `message.timeout.ms`, `broker.address.family=v4`.
  **There is no TLS and no SASL setting anywhere.** The OMS cannot talk to a secured broker today.
- **Outbox.** `kafka_outbox::run` drains three queues: `kafka_outbox` (order events, fan out to orders and fills topics),
  `kafka_position_outbox` (positions), `alert` rows with `published_at IS NULL`. `pending_count` counts all three.
  `records_for`, `position_record` and `alert_record` turn rows into `OutboxRecord { topic, key, payload }` (pure).
  The loop keeps an `OutageLog` for log lines only. **It keeps no state that a request can read** (no last send, no last error).
- **Admin routes.** `/admin/*` sits behind `auth::admin_middleware` (`main.rs` L1231). `jobs::api::admin_routes` is the pattern.
  OpenAPI: `ApiDoc` in `main.rs` and a committed `docs/openapi.json` with a drift test.
- **AppState** (`src/app_state.rs`) holds no Kafka value. It has a late-set pattern (`set_oidc_status`).
- **Web.** `pages/Events.tsx` reads `EventsSource` from `sampleFeeds.ts` for both tabs (`bus`, `published`). `sampleFeeds.test.ts` tests it.
- **Dependency.** `rdkafka 0.34` with feature `tokio`. A broker is not available in tests.

Conflicts with the task text:

- The task says `GET /events/kafka`. Admin routes live under `/admin`, so the paths are `/admin/events/kafka` and `/admin/events/kafka/endpoint`.
- "Same credentials as the producer": the producer has none. See decision 3.
- The task names topics `orders, fills, positions, alerts`. The real names come from config (`oms.fills` and so on; the orders name has no default).
  The API uses the configured names and a short `kind` (`orders`, `fills`, `positions`, `alerts`).
- `sampleEvents` cannot go whole. The Message bus tab still uses it. Only the `published` rows and stream value go.

## Goals

- Reader: a read-only consumer that shows the newest messages of the four topics, newest first, with filters.
- Endpoint view: brokers, security, client id, topics, per-partition watermarks, reachable or not, outbox backlog, last send, last error.
- Pending group: the unsent outbox rows, shown apart from the Kafka messages.
- Web: the "Published (Kafka)" tab on real data with an endpoint panel, filters and a payload side panel.
- Docs: operations and architecture notes.

## Non-goals

- No write to Kafka, no replay, no re-publish, no delete. No offset is ever moved or stored.
- No streaming or live tail. The page polls (refresh button and a slow interval).
- No other topics. Only the four topics in `KafkaConfig`.
- No TLS or SASL support (decision 3). No Avro or schema registry: payloads are JSON text.
- No full-text search over history. Filters work on the window that was read.
- No change to the producer, the outbox tables or `kafka_outbox::drain` behaviour.
- No compat shims. Public repo: no references to the user's servers.

## Decisions (my calls are marked **call**)

### Reader

1. **A consumer per request.** **call** Each request builds a `BaseConsumer` (rdkafka), reads, and drops it. Cost is a few connections,
   fine for one admin user. No pooling, no background task.
2. **No group, no offsets.** `group.id` is a throwaway `oms-events-reader-<uuid>`, new for each read, only because librdkafka wants one. `assign` never contacts the group coordinator, so no group exists on the broker and nothing is committed. The consumer never calls `subscribe`
   and never commits. Settings: `enable.auto.commit=false`, `enable.auto.offset.store=false`, `enable.partition.eof=false`.
   It uses `assign` with explicit offsets. A group member never exists, so no one's offsets move and no rebalance happens.
3. **Same settings as the producer, which means no security settings.** **call** The reader copies `bootstrap.servers`, `client.id`
   (suffix `-viewer`, so broker logs can tell it apart) and `broker.address.family=v4`. Config has no TLS or SASL keys, so the reader has none.
   The endpoint view reports `security: "plaintext"` from a pure function `security_of(&KafkaConfig)`. If a later change adds TLS or SASL keys,
   this function and the reader config are the only places to extend. The view never carries a username, password or key.
   No secrets at all, not even a SASL user name.
4. **Never block the runtime.** The reader is plain blocking rdkafka code. The handler runs it in `tokio::task::spawn_blocking`
   inside `tokio::time::timeout` (total 5 s). On timeout the handler returns 200 with what it has and a clear entry in `errors` (list) or `reachable: false` plus `error` (endpoint). The API never returns 5xx for a Kafka fault.
   A blocking thread that outlives the timeout stops by itself: every rdkafka call inside has its own short timeout and a deadline check.
5. **A thin trait for the I/O.** **call** `trait KafkaSource` has four sync methods: `partitions(topic)`, `watermarks(topic, partition)`,
   `offset_for_time(topic, partition, ms)` and `read(topic, partition, from_offset, max, deadline)`. The real type `RdKafkaSource` wraps a `BaseConsumer`.
   Tests use a `FakeSource`. All logic (window planning, filtering, merging, decoding) is pure and sits above the trait.
6. **Hard limits.**

   | Limit | Value |
   |---|---|
   | Default messages per partition | 200 |
   | `limit` (messages returned in total) | default 200, at most 1000 |
   | Messages read per partition | at most 1000, never more than the partition holds |
   | Request deadline | 5 s total; each rdkafka call at most 1 s |
   | Payload text in a row | at most 16 KiB; a longer one is cut on a character border and flagged `truncated` |
   | Header value | at most 1 KiB (same cut) |

### What is read

7. **Window per partition.** For each of the four topics, for each partition (from metadata): read `low..high` watermarks.
   - No `since`: start at `max(low, high - per_partition)`.
   - With `since`: `offsets_for_times` gives the first offset at or after the time. No such offset (all older) means an empty window. The start is then limited to
     at most `per_partition` messages before `high` (a long window is cut to the newest messages, and the response says `window_capped: true`).
   - Read from start to `high`. A partition with `low == high` is empty.
   The window is the only thing filters see. A search does not reach beyond it.
8. **Row.** `topic` (configured name), `kind`, `partition`, `offset`, `timestamp` (ms, as an RFC 3339 string; `null` if the broker gives none),
   `key` (text or null), `headers` (`[{key, value}]`, value as text), `payload` (JSON value when the bytes parse as JSON, else a string; invalid UTF-8 is
   decoded lossy and flagged `payload_is_text: true`), `truncated`.
   A payload that parses is returned as JSON, but the size cap is checked on the raw text first: a payload over 16 KiB is returned as a cut string, never parsed.
9. **Merge.** All rows of all partitions sort by `timestamp` descending, then topic, partition, offset descending (stable and total). Then `limit` applies.
10. **Filters.** `topic` (the kind or the full name; unknown value is a 400), `key` (exact match on the Kafka key), `q` (case-insensitive substring of the payload text, the key and header values), `since`
    (RFC 3339 time; also moves the window start, decision 7). Filters apply to the window after reading. `limit` applies last.

### Pending group

11. **Pending rows come from the outbox tables.** **call** `pending` has up to 100 rows per queue (order events, position changes, alerts), oldest first, built
    with the existing `fetch_batch`, `fetch_position_batch`, `fetch_alert_batch` and the pure `records_for`, `position_record`, `alert_record`.
    Each is a `{ topic, kind, key, payload }` with no partition, offset or time of its own (`queued_since` is the event time when the row has one).
    The topic, key and `q` filters apply to it too. `since` does not (an unsent row has no Kafka time).
    `pending_total` is `pending_count`, so the page can say "1 240 waiting, 300 shown".
    Read only: nothing is acked.
12. **Kafka not configured:** the list returns `configured: false`, `reason`, `messages: []`, and still returns `pending` (rows queue without Kafka).

### Endpoint view and outbox state

13. **`OutboxStatus`: minimal in-memory state in `kafka_outbox.rs`.** **call** A small `Arc<Mutex<..>>` shared by `run` and the API: `last_send_at`,
    `last_error` (text cut to 200 characters) with `last_error_at`, and `published_total` since start. `run` takes one more argument, the shared handle.
    It updates the state where it already handles `Ok(published)` and `Err(DrainError::Sink | Db)`. Std mutex, short sections, no `.await` inside.
    It is lost at a restart. `kafka_outbox::run` stays outside the job registry (as the jobs spec says).
14. **The handle reaches the API through `AppState`.** **call** A new `KafkaView { config: KafkaConfig, status: OutboxStatus }` is stored once with
    `AppState::set_kafka` (a `OnceLock`, set in `serve` when Kafka is configured). No value means not configured. A producer that failed to start still stores the view,
    with `last_error` set to that error, so the page explains why nothing is published.
15. **Endpoint response.**
    `configured`, `reason` (when not configured), `brokers` (list), `client_id`, `security` (`plaintext`), `topics` (`[{ kind, name, partitions: [{ partition, low, high }] }]`),
    `reachable`, `error` (text), `checked_at`, `outbox` (`{ pending, last_send_at, last_error, last_error_at, published_total }`).
    Brokers are shown as given (host:port). Anyone who put credentials in the broker string would see them, but the list is a plain `host:port` list by the librdkafka format, so the code
    strips anything before an `@` as a guard. `reachable` is true when the metadata call and every watermark call succeed. A topic that does not exist shows an empty partition list and a per-topic `error`.
    `outbox.pending` is `pending_count`; a DB error leaves it `null`.
16. **Endpoint is cheap.** Metadata plus `fetch_watermarks` for each partition (1 s each, 5 s total). No message is read.

### API

17. **`GET /admin/events/kafka?topic=&key=&q=&since=&limit=&per_partition=`** returns
    `{ configured, reason, generated_at, messages: [...], pending: [...], pending_total, window_capped, errors: [..] }`.
    A topic that fails to read adds an entry to `errors` (`{ topic, error }`) and the other topics still return. 400 for a bad `since`, `topic` or `limit`
    (limit above 1000 is cut to 1000, 0 is a 400). A deadline or connect error gives 200 with an `errors` entry.
18. **`GET /admin/events/kafka/endpoint`** returns the view of decision 15. Never fails with 5xx for a Kafka fault: that is `reachable: false` with `error`.
19. **Admin only, read only, no MFA.** Both routes sit in the `/admin` group. OpenAPI paths and schemas go into `ApiDoc`. `docs/openapi.json` is regenerated.

### Web

20. **The tab "Published (Kafka)" is real.** **call** The Events page keeps the Tabs. "Message bus" still renders the sample source with its badge.
    "Published (Kafka)" renders a new component `KafkaEvents` (own file, `pages/KafkaEvents.tsx`) with:
    - An endpoint panel (`Section`): a `Pill` for reachable or not, brokers, client id, security, outbox backlog, last send, last error, and one line per topic
      (`name  partitions  low-high`). Not configured: "Kafka is not configured" with the reason and the env variable name, and no table.
    - A toolbar: topic `Select` (All, orders, fills, positions, alerts), key `Input`, text `Input`, since `Input` with presets (15 min, 1 h, 24 h, any), a refresh `Button`.
      Same look as the other tab (`Input h-8`, `Section className="p-0"`, `Table`).
    - The table: Time, Topic (`Pill`), Partition:Offset, Key, Preview (first 80 characters of the payload text). The "pending" group is a second block
      below with the heading "Pending (not sent yet)", its count, and the same columns without partition and offset.
    - A side panel (shadcn `Sheet`) for the selected row: topic, partition, offset, time, key, headers, and the payload pretty printed (monospace, scrolls).
21. **Refresh.** `useQuery` with a 15 s refetch while the tab is open, plus the refresh button. The text and key filters are debounced 300 ms and sent to the API
    (the server filters, so a filter looks at the whole window, not only the rows on screen).
22. **Pure helpers, tested without a DOM.** `clients/web/src/kafkaEvents.ts`: query string builder, since presets, preview text, payload pretty print, row key, endpoint summary lines.
23. **Sample data:** `sampleFeeds.ts` loses the `published` rows and the `"published"` value of `BusEvent["stream"]`. `sampleEvents` stays for the bus tab. `sampleFeeds.test.ts` is updated.
    The "Sample data" badge shows only on the bus tab.
24. **403.** A non-admin gets "Admin only" in the tab, as the Jobs page does.

## Approaches

| | Choice | Why not the other |
|---|---|---|
| Reader lifetime | consumer per request (chosen) | A shared long-lived consumer: state, reconnect handling, a thread to own. Not needed for one admin. |
| Position | `assign` + explicit offsets, no group (chosen) | `subscribe` with a group: joins a group, can commit, can trigger rebalances. Forbidden by the brief. |
| Runtime | `BaseConsumer` in `spawn_blocking` (chosen) | `StreamConsumer`: also fine, but a plain blocking loop is easier to bound and to fake behind a sync trait. |
| Filtering | server side on the window (chosen) | Client side: would only see the rows that came back after the `limit`. |
| Pending | read from the outbox tables (chosen) | Estimate from watermark lag: cannot show the events themselves. |
| Last send/error | small in-memory state (chosen) | A DB table: write load on the outbox hot loop for a diagnostic. |
| Where status lives | `AppState` `OnceLock` (chosen) | Global static: hidden state, hard to test. |

## Risks

- A topic with a huge partition count or slow broker eats the 5 s. The result then reports errors per topic, not nothing.
- Messages in the window can be compacted or expired between the watermark call and the read. The reader treats a read that starts below `low` as starting at `low`.
- librdkafka may log a warning about a missing `group.id` or an unused one. The `group.id` is a throwaway `oms-events-reader-<uuid>`; the group is never joined.
- A payload is shown to an admin as stored. Order events can hold client data. This is an admin-only page, as the order event API is.
- No integration test with a broker runs in CI. The real source has `#[ignore]` tests named `real_kafka` for a manual run against a local broker.
- Memory state (`OutboxStatus`) resets at restart, so `last_send_at` is empty until the first publish.

## Steps and release points

Task 1 gives the pure logic, no I/O. Task 2 adds the real source and the outbox state. Task 3 adds the routes. Task 4 is the web tab. Task 5 is docs.
Each release point works without the later ones (after Task 3 the API is usable with curl, the page still shows the sample tab).
