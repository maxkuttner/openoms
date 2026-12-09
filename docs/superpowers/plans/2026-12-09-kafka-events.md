# Kafka Events Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The "Published (Kafka)" tab of the Events page shows what the OMS really published: the newest messages of the four OMS topics, the endpoint and its health, and the outbox rows that wait. The sample Kafka rows go.

**Architecture:** A pure module (`src/kafka_events.rs`) holds the types, window planning, payload decoding, filtering and merging, and a sync trait `KafkaSource` for the I/O. `src/kafka_reader.rs` implements the trait with a read-only rdkafka `BaseConsumer` (explicit `assign`, no group join, no commit, throwaway `oms-events-reader-<uuid>` group.id), made per request and run in `spawn_blocking` under a 5 s deadline. The outbox loop writes a small in-memory `OutboxStatus` (last send, last error). Two admin routes read them. The web tab renders an endpoint panel, a filtered table, a pending group and a payload side panel.

**Tech Stack:** Rust (axum, rdkafka 0.34, sqlx, tokio, utoipa), React + TS with shadcn/ui, Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-09-kafka-events-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- Unit tests in this plan need no database and no broker: `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms <filter>`.
- Never use the `.env` database. `#[ignore]` DB tests run only with `OMS_TEST_DATABASE_URL` set to a throwaway Postgres (`docker run -d --rm -p 5433:5432 --shm-size=1g -e POSTGRES_PASSWORD=pw postgres:16`), always with `-- --ignored --skip real_docker` (real_docker deletes `oms-postgres`/`oms-pgdata`). Every test pool comes from `strategies::test_support::dev_pool`.
- No broker is available here. Any test that needs a broker is `#[ignore]` and its name contains `real_kafka`. Never run the ignored `real_kafka` tests against a shared or production broker; they read only, but need `OMS_TEST_KAFKA_BROKER` set to a local one.
- Reader rules: never `subscribe`, never commit, never store offsets. `enable.auto.commit=false`, `enable.auto.offset.store=false`. Use `assign` with explicit offsets. Every rdkafka call has a timeout of at most 1 s, and the whole request at most 5 s.
- No secret in any response or log line: no broker credentials, user name, password or key. The security field is derived from config by a pure function.
- Limits: default 200 messages per partition, `limit` at most 1000, payload text at most 16 KiB, header value at most 1 KiB.
- `kafka_outbox::drain` and the producer keep their behaviour. The only change in `kafka_outbox::run` is that it records the outcome in `OutboxStatus`. No `.await` while the status mutex is held.
- Admin routes are `/admin/events/kafka` and `/admin/events/kafka/endpoint` (the task text says `/events/kafka`; admin routes live under `/admin`).
- Code comments: short, plain, ASD-STE100 style. UI: shadcn/ui and the app theme only. Web tests are `node:test`, pure helpers, no DOM.
- Single user, prerelease: no compat shims. Public repo: no references to the user's servers.
- Commit per task, conventional commits. After the last task run `graft build`.
- A release is a separate step. The docs-site publishes on push to main, but users install the latest release. Tell the user a release is owed. Do not cut one.

## Review Focus

1. A reader that can move someone's offsets or block the runtime (a `subscribe`, a commit, a blocking call on a tokio worker, a missing timeout). -> Task 2 `reader_config_never_commits_or_joins_a_group`; Task 3 `slow_source_hits_the_deadline_and_returns`.
2. A secret in a response (broker string with `user:pw@`, SASL values). -> Task 1 `endpoint_info_has_no_secrets`, `brokers_drop_anything_before_an_at_sign`.
3. A wrong window or merge (an off-by-one at `low`/`high`, `since` with no match, wrong order). -> Task 1 `window_*`, `merge_*` tests.
4. A filter that sees less than the whole window, or a limit applied before the filter. -> Task 1 `filters_run_before_the_limit`.
5. A payload that breaks the page (invalid UTF-8, huge text, cut in a multi-byte character). -> Task 1 `payload_*` tests.
6. An outbox change that hurts the hot loop, or a wrong "last error". -> Task 2 `status_records_send_and_error`, existing `kafka_outbox` tests stay green.
7. A leak or a wrong route (non-admin access, 5xx on a Kafka fault, a bad `since` accepted). -> Task 3 tests.
8. A tab that still shows sample data or hides the "not configured" state. -> Task 4 `no_published_sample_left`, `not_configured_summary`.

---

### Task 1: Pure core, no I/O

**Files:**
- Create: `src/kafka_events.rs`
- Modify: `src/main.rs` (`mod kafka_events;` next to `mod kafka_outbox;`)

**Interfaces:**
- Produces (`kafka_events`):
  - `pub enum Kind { Orders, Fills, Positions, Alerts }` with `as_str()` and `parse(&str)`; `pub fn topic_for(kind, &KafkaConfig) -> &str`; `pub fn kind_of(topic, &KafkaConfig) -> Option<Kind>`; `parse_topic_filter(value, &KafkaConfig) -> Result<Kind, String>` (accepts the kind or the full name).
  - `pub struct RawMessage { pub partition: i32, pub offset: i64, pub timestamp_ms: Option<i64>, pub key: Option<Vec<u8>>, pub headers: Vec<(String, Vec<u8>)>, pub payload: Option<Vec<u8>> }`.
  - `pub trait KafkaSource { fn partitions(&self, topic: &str) -> Result<Vec<i32>, String>; fn watermarks(&self, topic: &str, partition: i32) -> Result<(i64, i64), String>; fn offset_for_time(&self, topic: &str, partition: i32, ms: i64) -> Result<Option<i64>, String>; fn read(&self, topic: &str, partition: i32, from: i64, max: usize, deadline: Instant) -> Result<Vec<RawMessage>, String>; }` (sync, `Send`).
  - `pub struct Message { pub topic: String, pub kind: Kind, pub partition: i32, pub offset: i64, pub timestamp: Option<DateTime<Utc>>, pub key: Option<String>, pub headers: Vec<Header>, pub payload: serde_json::Value, pub payload_is_text: bool, pub truncated: bool }` and `pub struct Header { pub key: String, pub value: String }`. `decode(topic, kind, raw) -> Message`. Constants `MAX_PAYLOAD`, `MAX_HEADER`, `MAX_LIMIT`, `DEFAULT_PER_PARTITION`, `MAX_PER_PARTITION`.
  - `pub struct Window { pub from: i64, pub count: usize, pub capped: bool }` and `pub fn plan_window(low, high, per_partition: usize, since_offset: Option<Option<i64>>) -> Window` (outer `None`: no `since`; `Some(None)`: `since` given, no offset at or after it, so an empty window).
  - `pub struct Filter { pub kind: Option<Kind>, pub key: Option<String>, pub q: Option<String>, pub since: Option<DateTime<Utc>> }` with `matches(&Message) -> bool`; `pub fn merge(rows: Vec<Message>, limit: usize) -> Vec<Message>` (newest first, total order: timestamp desc, topic, partition, offset desc; `None` timestamp sorts last).
  - `pub struct Read { pub messages: Vec<Message>, pub errors: Vec<TopicError>, pub window_capped: bool }` and `pub fn read_window(source: &dyn KafkaSource, cfg: &KafkaConfig, filter: &Filter, per_partition: usize, limit: usize, deadline: Instant) -> Read`. One topic that fails adds a `TopicError { topic, error }`; the others still return. The deadline is checked between partitions; when it passes, the rest are skipped and one error `deadline reached` is added.
  - `pub struct EndpointInfo { pub brokers: Vec<String>, pub client_id: String, pub security: &'static str, pub topics: Vec<(Kind, String)> }`, `pub fn endpoint_info(&KafkaConfig) -> EndpointInfo`, `pub fn security_of(&KafkaConfig) -> &'static str` (always `plaintext` today), `pub fn clean_brokers(list: &str) -> Vec<String>` (split on commas, trim, drop empties, drop anything up to the last `@`).
  - `pub struct Pending { pub topic, kind, key, payload: serde_json::Value, queued_since: Option<DateTime<Utc>> }` and `pub fn pending_from(records: Vec<OutboxRecord>, cfg) -> Vec<Pending>` plus `Filter::matches_pending` (topic, key, `q`; `since` is ignored).
- Behaviour:
  - `plan_window`: empty when `low >= high`. No `since`: `from = max(low, high - per_partition)`. With `since` and an offset `o`: `from = max(o, low)`; if `high - from > per_partition` then `from = high - per_partition` and `capped = true`. With `since` and no offset: empty. `count = high - from`.
  - `decode`: key as lossy text. Payload over `MAX_PAYLOAD` bytes: text cut on a character border, `truncated = true`, never parsed. Else valid JSON: `payload` is the parsed value. Else text (lossy), `payload_is_text = true`. A missing payload is `null`. Header values cut at `MAX_HEADER`.
  - `Filter::matches`: `key` is exact. `q` is a case-insensitive substring of the payload text (re-serialised for JSON), the key, and the header values. `since` compares the timestamp (a message with no timestamp does not match a `since`). `kind` is exact.
  - `read_window`: for each kind (skipped when the filter names another) for each partition: `watermarks`, optional `offset_for_time`, `plan_window`, `read`, decode, filter. Merge and limit happen after all filtering.

- [ ] **Step 1: Write the failing tests** in `src/kafka_events.rs` `mod tests` (plain `#[test]`, a `FakeSource` holding `HashMap<(String, i32), Vec<RawMessage>>` and low/high; it counts calls and can sleep or fail on demand):
  - `window_reads_the_newest_n` (low 0, high 1000, per_partition 200: from 800, count 200)
  - `window_never_starts_below_low` (low 950, high 1000, per_partition 200: from 950)
  - `window_is_empty_when_low_equals_high`
  - `window_since_starts_at_the_offset_and_caps` (offset 100 of 1000, per_partition 200: from 800, capped)
  - `window_since_with_no_match_is_empty`
  - `window_since_below_low_starts_at_low`
  - `payload_json_is_parsed`, `payload_text_is_kept_as_text` (flag set), `payload_invalid_utf8_is_lossy`, `payload_over_the_cap_is_cut_and_not_parsed` (multi-byte character at the cut, no panic), `payload_none_is_null`, `header_value_is_cut`
  - `merge_orders_newest_first_with_a_total_order` (equal timestamps break by topic, partition, offset), `merge_puts_missing_timestamps_last`, `merge_applies_the_limit`
  - `filters_run_before_the_limit` (the only match is the oldest of 500 rows; limit 5 still returns it)
  - `filter_key_is_exact`, `filter_text_is_case_insensitive_and_covers_key_and_headers`, `filter_since_drops_older_and_untimed_messages`, `filter_pending_ignores_since`
  - `topic_filter_accepts_kind_or_full_name_and_rejects_others`
  - `one_failing_topic_does_not_hide_the_others` (fake fails `fills`: messages from the other three, one `TopicError`)
  - `a_kind_filter_reads_only_that_topic` (the fake sees no call for the other topics)
  - `slow_source_hits_the_deadline_and_returns` (a past deadline: no `read` call, error `deadline reached`)
  - `endpoint_info_has_no_secrets` (config with broker `user:pw@host:9092,host2:9093`: the serialised info contains no `user`, no `pw`)
  - `brokers_drop_anything_before_an_at_sign`, `brokers_split_trim_and_skip_empty`
  - `security_is_plaintext_without_tls_or_sasl_config`
  - `pending_records_map_to_kind_and_json` (an `OutboxRecord` on the fills topic becomes kind `fills`, payload parsed)

- [ ] **Step 2: Run, expect a compile failure** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms kafka_events` -> FAIL (module missing).

- [ ] **Step 3: Implement.** Keep it plain: small functions, no clocks inside (the deadline is passed in; `Instant::now()` only in `read_window` for the deadline check). Reuse `KafkaConfig::topics()` and `OutboxRecord`. Cut text with `char_indices` so a character is never split.

- [ ] **Step 4: Run, expect pass** the same command, then `cargo clippy --bin oms` and fix warnings in the new file.

- [ ] **Step 5: Commit** `feat(kafka): pure window, decode, filter and merge for the events reader`

---

### Task 2: Real source, outbox status and AppState wiring

**Files:**
- Create: `src/kafka_reader.rs`
- Modify: `src/kafka_outbox.rs` (add `OutboxStatus`, pass it to `run`), `src/kafka.rs` (`KafkaConfig::reader_config() -> ClientConfig` so the settings sit beside the producer's), `src/app_state.rs` (`kafka: Arc<OnceLock<KafkaView>>`, `set_kafka`, `kafka() -> Option<&KafkaView>`), `src/main.rs` (`mod kafka_reader;`, build the view and call `state.set_kafka`, pass the status to `kafka_outbox::run`)

**Interfaces:**
- Produces:
  - `kafka::KafkaConfig::reader_config(&self) -> ClientConfig`: `bootstrap.servers`, `client.id = <client_id>-viewer`, `broker.address.family = v4`, `group.id = oms-events-reader-<uuid>` (new per call; assign-only, no coordinator contact, nothing committed), `enable.auto.commit = false`, `enable.auto.offset.store = false`, `enable.partition.eof = false`, `session.timeout.ms` left at default. A pure function; tests read the map back with `get`.
  - `kafka_reader::RdKafkaSource` (holds one `BaseConsumer`), `RdKafkaSource::connect(&KafkaConfig) -> Result<Self, String>`, and `impl KafkaSource`:
    `partitions` from `fetch_metadata(Some(topic), 1 s)`; `watermarks` from `fetch_watermarks(topic, p, 1 s)`; `offset_for_time` from `offsets_for_times` (the offset `End` or an error means `None`); `read` does `assign` of one partition at `Offset::Offset(from)`, polls with a 200 ms timeout until `max` messages, the end offset or the deadline, then `unassign`. A message error ends the read with that error text.
  - `kafka_outbox::OutboxStatus` (cheap `Clone`, inside an `Arc<Mutex<..>>`): `record_published(n, now)`, `record_error(text, now)` (cut to 200 characters), `snapshot() -> OutboxSnapshot { last_send_at, last_error, last_error_at, published_total }`.
  - `kafka_outbox::run(pool, sink, order_rx, topics, status: OutboxStatus)`. In the existing `match`: `Ok(published)` with `published > 0` calls `record_published`; `Err(Sink { error, .. })` and `Err(Db(e))` call `record_error`.
  - `app_state::KafkaView { pub config: KafkaConfig, pub status: OutboxStatus }`. In `serve`, when `KafkaConfig::from_env` is `Ok` the view is stored even if the producer failed to start (its error goes into `status` with `record_error`).

- [ ] **Step 1: Write the failing tests**
  - `src/kafka.rs`: `reader_config_never_commits_or_joins_a_group` (reads `enable.auto.commit` = `false`, `enable.auto.offset.store` = `false`, client id ends with `-viewer`, bootstrap equals the producer's)
  - `src/kafka_outbox.rs`: `status_records_send_and_error` (send count adds up; an error text is cut to 200 characters on a character border; a later send keeps the last error), `status_starts_empty`
  - `src/kafka_reader.rs` (all `#[ignore]`, need `OMS_TEST_KAFKA_BROKER`, a local broker; run by hand): `real_kafka_reads_the_newest_messages_without_moving_offsets` (produce 5 records to a temp topic, read, check a consumer group of that name has no committed offsets), `real_kafka_since_finds_the_first_offset`, `real_kafka_unreachable_broker_returns_an_error_before_the_deadline`
  - The existing `kafka_outbox` tests keep passing (the `run` signature is the only change; `drain` tests do not call `run`).

- [ ] **Step 2: Run, expect failure** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms kafka` -> FAIL (missing items).

- [ ] **Step 3: Implement.** Keep `read` simple and bounded: one partition at a time, `assign` then poll then `unassign`. Check `Instant::now() >= deadline` before every poll. Clamp the poll timeout to the time left. Do not add TLS or SASL keys here (spec decision 3). Update `serve` call sites of `kafka_outbox::run`. Check with `graft callers run --depth 1` that no other caller exists.

- [ ] **Step 4: Run, expect pass** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms kafka` (ignored tests stay ignored). Optional, by hand with a local broker: `OMS_TEST_KAFKA_BROKER=localhost:9092 OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms real_kafka -- --ignored`. Then `cargo clippy --bin oms`.

- [ ] **Step 5: Commit** `feat(kafka): read-only rdkafka source and outbox status`

---

### Task 3: REST API and OpenAPI

**Files:**
- Create: `src/kafka_events_api.rs`
- Modify: `src/main.rs` (`mod kafka_events_api;`, `.merge(kafka_events_api::admin_routes())` in the admin group, schemas and paths in `ApiDoc`), `docs/openapi.json` (regenerated: `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo run -- openapi > docs/openapi.json`; check the exact command in `main.rs` L724 first)

**Interfaces:**
- Produces:
  - `pub fn admin_routes() -> Router<AppState>`: `GET /admin/events/kafka` (`list_kafka_events`) and `GET /admin/events/kafka/endpoint` (`kafka_endpoint`).
  - Query `KafkaEventsQuery { topic, key, q, since, limit, per_partition }` with `parse_query(&KafkaConfig) -> Result<(Filter, usize, usize), String>` (pure; `limit` default 200, 0 is an error, above 1000 is cut to 1000; `per_partition` default 200, cut to 1000; `since` is RFC 3339).
  - Responses `KafkaEventsResponse { configured, reason, generated_at, messages, pending, pending_total, window_capped, errors }` and `EndpointResponse { configured, reason, brokers, client_id, security, topics, reachable, error, checked_at, outbox }` with `ToSchema`.
  - `fn endpoint_response(view: Option<&KafkaView>, source: Result<&dyn KafkaSource, String>, pending: Option<i64>, now) -> EndpointResponse` (pure: topics and watermarks through the trait; `reachable` is true only if every call worked).
  - `run_blocking(f, secs)` helper: `spawn_blocking` inside `tokio::time::timeout`; a timeout or a join error becomes an error string.
- Behaviour:
  - Not configured (`state.kafka()` is `None`): list returns 200 with `configured: false`, `reason: "KAFKA_BROKER is not set"` (the real reason from `KafkaConfig::from_env` is not kept, so the text is fixed), no messages, and still the pending rows. Endpoint returns `configured: false` and nothing else.
  - Configured: the list builds an `RdKafkaSource` inside `spawn_blocking`, runs `read_window` with a 5 s deadline, then reads pending rows with the existing `fetch_*` functions (100 each, errors become an entry in `errors`), then applies the filters to pending. A connect error or a timeout with nothing read: 504 with a short text. A partial result is a 200 with `errors`.
  - Endpoint never returns 5xx for a Kafka fault: `reachable: false` and `error`. `outbox.pending` is `null` when the DB count fails.
  - No secret in any field (spec decision 3 and 15).

- [ ] **Step 1: Write the failing tests** (pure ones need no DB; handler tests use the same app-building helper as `jobs::api` tests, DB ones are `#[ignore]` and run on the throwaway Postgres):
  - `query_defaults_and_caps` (limit 5000 becomes 1000; limit 0 is an error; per_partition default 200)
  - `query_rejects_a_bad_since_and_an_unknown_topic`
  - `endpoint_response_is_reachable_only_when_every_call_works` (fake source: one watermark fails, `reachable` false, `error` set)
  - `endpoint_response_lists_topics_with_watermarks`
  - `endpoint_response_has_no_secrets` (broker with `user:pw@`)
  - `not_configured_endpoint_says_so`
  - `run_blocking_returns_an_error_on_timeout` (a closure that sleeps 2 s, timeout 100 ms)
  - `pending_group_is_filtered_by_topic_key_and_text`
  - DB, `#[ignore]`: `not_configured_list_still_returns_pending` (insert one `kafka_outbox` row, state without a view: `configured` false, one pending row, `pending_total` 1), `non_admin_is_refused` (non-admin gets 403 on both routes), `routes_are_in_the_openapi_doc`
  - The `docs/openapi.json` drift test stays green.

- [ ] **Step 2: Run, expect failure** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms kafka_events_api` -> FAIL.

- [ ] **Step 3: Implement.** Add `utoipa::path` blocks like `jobs::api::list_jobs`, tag `admin`, security `bearer_token`. Regenerate `docs/openapi.json`. Log a Kafka fault at `warn` with no secret.

- [ ] **Step 4: Run, expect pass** the same command; DB tests with `OMS_TEST_DATABASE_URL=... cargo test --bin oms kafka_events_api -- --ignored --skip real_docker`; then `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms` (all non-ignored tests) and `cargo clippy --bin oms`.

- [ ] **Step 5: Commit** `feat(kafka): admin endpoints for kafka messages and endpoint health`

---

### Task 4: Web tab on the real source

**Files:**
- Create: `clients/web/src/api/kafkaEvents.ts` (types, `useKafkaEvents(filters)`, `useKafkaEndpoint()`), `clients/web/src/kafkaEvents.ts` (pure helpers), `clients/web/src/kafkaEvents.test.ts`, `clients/web/src/pages/KafkaEvents.tsx`
- Modify: `clients/web/src/pages/Events.tsx` (the "published" tab renders `KafkaEvents`, the sample badge only on "bus"), `clients/web/src/sampleFeeds.ts` (drop the three `published` rows and `"published"` from `BusEvent["stream"]`), `clients/web/src/sampleFeeds.test.ts`

**Interfaces:**
- Produces (`kafkaEvents.ts`, all pure):
  - `buildQuery(f: { topic, key, q, since, limit }): string` (skips empty values, encodes, `topic=all` is skipped).
  - `SINCE_PRESETS` (`any`, `15m`, `1h`, `24h`) and `sinceFromPreset(preset, now: Date): string | undefined` (RFC 3339).
  - `previewText(payload: unknown, max = 80): string` (JSON compact, strings as is, cut with an ellipsis).
  - `prettyPayload(payload: unknown): string` (2-space JSON; a string stays a string).
  - `rowKey(m)`: `topic:partition:offset`; `pendingKey(p, i)`.
  - `endpointLines(e): { label, value }[]` (brokers, client id, security, outbox backlog, last send, last error) and `topicLine(t)`: `name  3 partitions  low 0 / high 1204`.
  - `statusLabel(e): { tone, text }` (`Not configured`, `Unreachable`, `Connected`).
- Behaviour of the page (spec decision 20 to 24): endpoint panel on top; toolbar with a topic `Select`, key and text `Input` (debounced 300 ms), since preset `Select`, refresh `Button`; table of messages; "Pending (not sent yet)" block with its count; a `Sheet` with the selected payload. Not configured: panel with the reason and no table. 403: "Admin only". Error: a short red line, as the Jobs page does. Refetch every 15 s while the tab is mounted.

- [ ] **Step 1: Write the failing tests** (`node:test`, no DOM) in `kafkaEvents.test.ts` and `sampleFeeds.test.ts`:
  - `buildQuery_skips_empty_and_all`, `buildQuery_encodes_text`
  - `sinceFromPreset_any_is_undefined`, `sinceFromPreset_1h_is_an_hour_before_now`
  - `previewText_cuts_long_payloads`, `previewText_compacts_json`
  - `prettyPayload_indents_json_and_keeps_text`
  - `rowKey_is_unique_per_partition_and_offset`
  - `endpointLines_never_print_a_missing_value_as_undefined`
  - `topicLine_shows_partitions_and_watermarks`
  - `not_configured_summary` (`statusLabel` gives `Not configured`), `unreachable_summary`
  - `no_published_sample_left` in `sampleFeeds.test.ts` (`sampleEvents.events("bus", "")` still works; no row has stream `published`); remove the old `published` assertions.

- [ ] **Step 2: Run, expect failure** `cd clients/web && npm test` -> FAIL (module missing).

- [ ] **Step 3: Implement.** First `grep -rn "published\|sampleFeeds" clients/web/src` to find other users of the removed value. Use `Table`, `Section`, `Pill`, `Input`, `Select`, `Sheet`, `Button`, `Tabs` from the app. Match the look of the bus tab (`Input h-8`, `Section className="p-0"`, `num whitespace-nowrap text-muted-foreground` for times, `Pill tone="warn" className="font-mono"` for the topic). Then `cd clients/web && npx tsc --noEmit` and the project lint command from `package.json`.

- [ ] **Step 4: Run, expect pass** `cd clients/web && npm test`, `npx tsc --noEmit`. By hand once, against a dev OMS without Kafka: the tab shows "Kafka is not configured" and the pending group; with Kafka (if available) the table fills. Say in the commit or PR which of these was not checked.

- [ ] **Step 5: Commit** `feat(web): events page shows the real kafka messages, endpoint and pending rows`

---

### Task 5: Docs

**Files:**
- Modify: `docs-site/src/content/docs/operations/service.md` (new section "Kafka events" after "Background jobs"), `docs-site/src/content/docs/configuration/reference.md` (one line under the Kafka rows: the page reads the same topics, no extra setting), `docs-site/src/content/docs/concepts/architecture.mdx` (one sentence after the Kafka outbox sentence), `docs/contributing/architecture.md` (a section "Kafka events reader" and a row in "Where things live")

**Interfaces:** none. The service page section covers:
- What the tab shows: the endpoint panel, the messages (newest first), the pending group.
- The read is read only: no consumer group, no offsets stored or moved. Limits (200 per partition, 1000 total, 5 s).
- Filters work on the window that was read, not on all history.
- Security: the OMS has no TLS or SASL setting today, so the panel says `plaintext`. No credentials are shown.
- Not configured: what the tab says and which variables to set.
- API: the two admin paths.

The architecture note (`docs/contributing/architecture.md`) says: the pure logic is `src/kafka_events.rs`, the I/O is `src/kafka_reader.rs` behind `KafkaSource`, the status is `OutboxStatus` in `src/kafka_outbox.rs`, the routes are in `src/kafka_events_api.rs`; to add a topic, add it to `KafkaConfig`, `Kind` and the web topic list; broker tests are `#[ignore]` and named `real_kafka`.

- [ ] **Step 1: Write the failing check.** Add the section heading with no body to `operations/service.md`.

- [ ] **Step 2: Run** `cd docs-site && npm run build` -> PASS with the heading only. Check the paths and limits in the text against the code with `graft grep "MAX_LIMIT"` and `graft grep "admin_routes"`.

- [ ] **Step 3: Write** the sections. Plain language, short sentences, the style of the Background jobs section.

- [ ] **Step 4: Run, expect pass** `cd docs-site && npm run build`. Then `graft build` at the repo root.

- [ ] **Step 5: Commit** `docs(kafka): kafka events section and architecture note`
