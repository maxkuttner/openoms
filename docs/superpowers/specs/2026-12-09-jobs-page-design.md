# Jobs page: design

Linear ERO-37 "Show the actual jobs and their state". Date: 2026-12-09. Base: v0.36.0.

## Intent

The Jobs page shows five made-up jobs ("Sample data" badge). The OMS runs about 19 real background jobs
that keep it correct: they expire orders, trip loss limits, measure TCA, fetch closes, prune bars.
Today an operator cannot see if one of them is alive. A dead loop is silent until its symptom shows later.
The page must show the real loops, when each last ran, what it did, and a flag when one has stopped.

Approved scope: list, last run, next expected run, status, stale flag, run history. Read only, admin only.
"Run now" and "New job" are out of scope. The Events sample is a different page and stays.

## What exists today

- **Loops.** `serve` in `src/main.rs` (L1560 to L1850) spawns the loops. Each has its own `loop { ... sleep }`.
  No loop records that it ran. The only trace is a `tracing` line, and most idle passes log nothing.
- **Supervision.** `risk_watch`, `approvals`, `stop_watch`, `allocations::finalize`, `algos::run` and `tca::sweep`
  run `run` in a child task and restart it 5 s (60 s for TCA) after a panic. The restart is only a log line.
  `expiry`, `jobs::eod_sweep`, `futures::sync`, `closes`, `data_plans`, `bar_store::run_prune` and the
  session sweep are not supervised. A panic ends the task for good.
- **Daily helper.** `jobs::schedule::daily(name, at, retry, task)` runs a task at a UTC time with retries on `Outcome::NotReady`.
  `jobs::schedule::next_run(now, at)` gives the next time. Three loops use `daily`.
- **One-off jobs.** Table `job` (kinds `universe_load` and `expiry_sweep`), `src/jobs/mod.rs`, `src/jobs/api.rs`.
  REST: `GET /admin/jobs` (`list_jobs`) and `GET /admin/jobs/:id`. The web Task Center and `JobsIndicator` read them.
  A scheduled expiry pass that expires something already writes an `expiry_sweep` row here. It stays.
- **Web.** `clients/web/src/pages/Jobs.tsx` reads `sampleJobs` from `sampleFeeds.ts`. It has a "New job" button and a
  "Run now" column, both disabled with a "Not wired yet" tooltip. Route `jobs` in `App.tsx`. Tests are `node:test` with no DOM.
- **Admin routes.** All `/admin/*` routes sit behind `auth::admin_middleware` (`main.rs` L1229). Read-only, no MFA.
- **Migrations.** Last oms migration is `0097_DROP_COPY.sql`. `assets.rs` asserts 98 oms migrations.

The task text says `GET /jobs`. The real path is `GET /admin/jobs`. The new paths are under `/admin/jobs/scheduled`.

## Goals

- A job registry: each periodic loop registers a name, a description and a schedule.
- Each pass is recorded: start, end, status (`ok`, `failed`, `running`) and a short note.
- Stored history: the last 200 runs per job, pruned daily.
- REST: scheduled jobs with last run, next expected run, status and a stale flag. Run history per job.
- Web: the Jobs page shows the real data in two sections (scheduled, one-off). The sample badge goes.
- Docs: an operations section and an architecture note.

## Non-goals

- No "Run now", no "New job", no pause, no edit of a schedule. Nothing on this page writes.
- No cron parser. A schedule is code. The page only shows it.
- No alert, email or push when a job goes stale. The flag is on the page and in REST. A later step can read it.
- No history of streams or actors (see decision 1).
- No change to the `job` table, to `GET /admin/jobs`, to the Task Center or to `JobsIndicator`.
- No multi-process view. The registry lives in memory of the one OMS process. One user, prerelease.
- No compat shims. Public repo: no references to the user's servers.

## Decisions (my calls are marked **call**)

### What is a job

1. **A job is a periodic pass.** A pass starts, does bounded work, and ends. Then the loop waits for a timer or a poke. **call**
   A stream or an actor is not a job. It holds a connection or a channel and never "ends a pass".
   Its health is already shown elsewhere (feed status, venue session status, Kafka lag). It is not in the registry:

   | Not a job | Where | Why |
   |---|---|---|
   | `order_engine::run` | `order_engine.rs:20` | The actor of the order lane. Runs for the life of the process. |
   | `mark_router::run` | `mark_router.rs:144` | Routes marks from feeds. A stream. |
   | `market_data::run` and the feed tasks | `market_data.rs:132` | Subscriptions. A stream. |
   | `live_bars` (`spawn`, `store`, `run`) | `live_bars.rs:413` | Builds candles from the trade tap. A stream. |
   | `kafka_outbox::run` | `kafka_outbox.rs:405` | A bridge on the order lane. It has its own outage log. **call** |
   | FIX sessions, `dropcopy::send::report_loop` | `dropcopy/send.rs:209` | Event driven on the order lane. No timer. |
   | `reconciler::spawn_with` tasks | `reconciler.rs:194` | The tasks are tied to a venue connection. Only the order recon pull inside them is a job (`order_recon`, decision 2). |
   | contingency event arm | `contingency.rs` `supervise` | The `rx.recv()` arm does work for one event. Only the sweep arm is a job. |
   | `jobs::universe` | `jobs/universe.rs` | On demand. It is a one-off job in the `job` table. |

2. **Nineteen jobs.** Name, schedule, where the pass is, and the note. "Fast" means the period is under 1 hour.

   | Name | Schedule | Pass (file, function) | Note on a pass that did something |
   |---|---|---|---|
   | `order_recon` | on event (reconnect, poll, gap) | `reconciler.rs` `spawn_with`: the `pull()` call in the trigger task | `IBKR_TWS: 12 orders checked, 0 mismatches` |
| `risk_watch` | on event, 30 s fallback | `risk_watch.rs` `run`: the part after the debounce | `1 limit tripped` |
   | `approval_expiry` | every 60 s | `approvals.rs` `run`: `expire_due` | `3 held orders timed out` |
   | `stop_watch` | on event, 30 s fallback | `stop_watch.rs` `run`: `pass` | `2 stops fired` |
   | `contingency_sweep` | every 30 s | `contingency.rs` `supervise`: the `sweep` calls | `1 cancelled, 2 sent` |
   | `allocation_finalize` | on event, 5 s fallback | `allocations/finalize.rs` `run`: `sweep` | `2 orders allocated` |
   | `tca_sweep` | every 60 s | `tca/sweep.rs` `run`: `run_once` | `3 orders measured` |
   | `algo_scheduler` | on event, 5 s fallback | `algos/run.rs` `run`: `pass` | `4 children sent` |
   | `closes` | every 60 s | `closes.rs` `run`: `tick` | `2 closes stored` |
   | `data_plan_flush` | every 5 s | `data_plans.rs` `run`: the inner `flush` loop | `12 observations written` |
   | `expiry` | every 1 h | `expiry.rs` `run`: `run_once` | `2 recomputed, 1 expired` |
   | `session_sweep` | every 1 h | `main.rs` L1757 loop (move to `sessions::run_sweep`) | `5 sessions removed` |
   | `bar_prune` | every 1 h | `bar_store.rs` `run_prune`: `prune` | `1200 bars deleted` |
   | `eod_sweep` | daily 00:15 UTC | `jobs/eod_sweep.rs` `run`: `run_once` | `3 connections swept, 1 failed` |
   | `contract_refresh` | daily 02:00 UTC | `derivatives_api.rs` `run_daily_refresh`: `refresh_once` | `7 listings refreshed` |
   | `ibkr_instrument_refresh` | daily 06:00 UTC | `instruments_import.rs` `run_nightly` | `40 updated, 2 untradeable` |
   | `futures_sync` | every 24 h (first run 60 s after start) | `futures/sync.rs` `run`: `sync_roots` | `5 roots, 31 contracts` |
   | `data_plan_detect` | every 24 h (first run at start) | `data_plans.rs` `run`: `detect_all` | `2 detected, 1 failed` |
   | `job_run_prune` | daily 03:30 UTC | new, `jobs/registry.rs` | `300 rows deleted` |

   `order_recon` is a pure event job: it has no period (schedule text `on event`). One pass is one `pull()` of one connection
   (fills since the cursor, then the open-order snapshot). `pull` returns a report: orders checked by the snapshot, mismatches
   (orders the snapshot changed or closed, and fill gaps), and the errors. The note starts with the connection code.
   A pull that came from a reconnect (the `discover` flag), or that found a mismatch, or failed, stores a row. A pull from the poll timer
   with no mismatch and no error is `Idle` (counted). So there is one row per recon run after a reconnect, and no row per poll.
   An error in any account makes the pass `Failed` with the first error text.
   The jobs with a fallback in the table are interval jobs for the stale rule: the fallback is their period.

   The sweep `allocations::finalize::sweep` and the TCA sweep are already named "sweep" in code. The job name is the
   same word, so a log line and a job match. A job name is not `expiry_sweep`: that is a `kind` in the `job` table.

3. **A job registers when its loop starts.** **call** The loop calls `registry::register(&SPEC)` as its first line.
   `ibkr_instrument_refresh` returns early without an IBKR broker, and then it does not register, so it is not shown.
   A job that is in the code but whose loop never started is not shown either. A loop that started and then died is shown, as stale.

### The registry and the hot-path rule

4. **One call wraps a pass.** `registry::run(name, || async { ... Pass })`. The closure does the existing work and returns a `Pass`:
   `Idle` (nothing changed), `Done(note)` or `Failed(note)`. The loop keeps its own logging and its own sleep.
   A note is plain text, at most 200 characters (cut on a character border), no secrets. An error text is cut the same way.
5. **Recording is best effort. It never blocks and never fails the loop.** **call**
   - `run` does a short `std::sync::Mutex` section (no `.await` inside) for the in-memory state, then runs the closure, then another short section.
   - A row goes to a writer task through a bounded channel (`try_send`). A full channel drops the row and counts it. The loop never waits.
   - The writer inserts one row at a time with a 5 s timeout. A write error is logged at most once a minute and dropped.
   - `run` returns `()`. No `Result`. A registry fault cannot reach the loop. If no writer exists (a test, a CLI), only memory is used.
6. **Idle passes of a fast job are counted, not stored.** **call** Each job has in memory `passes_since_last_row` and `last_pass_at`.
   A `Done` or `Failed` pass stores a row and zeroes the counter. A fast job that is `Idle` only moves the counter and `last_pass_at`.
   So `data_plan_flush` (every 5 s) writes a row only when it wrote observations. The row keeps `skipped_passes`:
   the idle passes since the previous row, so the page can say "412 idle passes before this run".
   A slow job (period of 1 hour or more) stores every pass, with the note `nothing to do` for `Idle`. It is at most 24 rows a day.
7. **"Running" is memory only.** **call** A row is written once, at the end of the pass, with start and end. No row is "running" in the table.
   So a crash mid-pass leaves no half row, and each pass costs one insert at most. `status = running` in REST comes from memory.
   A guard clears the flag if the pass future is dropped or panics.
8. **A panic is a failed run.** The supervisors (`risk_watch`, `approvals`, `stop_watch`, `allocations::finalize`, `algos::run`, `tca::sweep`)
   call `registry::panicked(name, &error)` in the `Err` arm that logs "restarting". It stores a failed row, `restarted after panic: ...`.
   An unsupervised loop that panics cannot record anything. It goes stale by the rule in decision 10. That is why the flag exists.

### Stale, next run and status

9. **Schedule kinds.** `Every(d)`: period `d`. `OnEvent { fallback }`: an event loop that also wakes on a timer, so a pass happens at least
   every `fallback`. It is an interval job for the stale rule. `Daily { hour, minute }`: once a day at a UTC time. `Event`: a pure event job with no timer
   (`order_recon`). Text: `every 30 s`, `on event, at least every 30 s`, `daily 02:00 UTC`, `on event`.
10. **Stale rule.** **call**
    - Interval jobs (`Every`, `OnEvent { fallback }`): stale when no pass ended within `max(3 * period, 60 s)`. Reference time is the end of the
      last pass (idle or not), or the registration time if none. A pass that runs longer than that is stale too (a hung pass).
      A quiet fast job is not stale: idle passes count as passes. After a restart the registration time gives a new grace.
    - Daily jobs: stale when the expected run is more than 1 h late. The expected run is the latest scheduled time at or before `now`
      (`schedule::prev_run`). Stale when `now > expected + 1 h` and no pass ended at or after `expected`, and the job registered before `expected`.
      A retry attempt counts as a pass, so the nightly IBKR retry window (2 h) does not make the job stale by itself.
    - `Event` jobs are never stale. Nothing says when the next event comes.
11. **Next expected run.** `Every` and `OnEvent`: `reference + period`. `Daily`: `jobs::schedule::next_run(now, at)`.
    `Event`: none (`null`, the page shows "on event"). It can be in the past for a stale job. The page shows it as is.
    The OMS does not promise the time. It says "expected".
12. **Status.** `running` if a pass is in progress. Else the status of the last pass (`ok` or `failed`). An idle pass is `ok`.
    `unknown` if no pass has ended since the start.

### Storage

13. **Table `job_run`, migration 0098.** **call** One row per stored run:
    `id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY`, `job TEXT NOT NULL`, `started_at`, `finished_at TIMESTAMPTZ NOT NULL`,
    `status TEXT NOT NULL CHECK (status IN ('ok','failed'))`, `note TEXT NOT NULL DEFAULT '' CHECK (char_length(note) <= 200)`,
    `skipped_passes INTEGER NOT NULL DEFAULT 0`. Index `(job, started_at DESC)`.
    The key is an identity number: a run log has no natural key, and it is not an order-domain entity.
    The table is unprefixed (oms schema, `db/migrations/ods/oms/`).
14. **Keep 200 per job. Prune daily.** The `job_run_prune` job deletes rows past the 200th newest of each job.
    A job that is no longer registered keeps its last 200 until the same prune takes them (it prunes by `job`, not by registry).
    Writes at the worst case: `tca_sweep`, `closes`, `approval_expiry` and the like write only when they did something.
    `risk_watch` and `stop_watch` write only on a trip or a fire. The table stays in the low thousands of rows.

### API

15. **`GET /admin/jobs/scheduled`.** Returns `{ generated_at, jobs: [...] }`. A job:
    `name`, `description`, `schedule` (text), `period_seconds`, `status`, `stale`, `last_run` (the newest stored row, or null:
    `started_at`, `finished_at`, `duration_ms`, `status`, `note`, `skipped_passes`), `last_pass_at` (memory, or null),
    `passes_since_last_run`, `next_expected_at` (null for an event job). Order: stale first, then failed, then name.
    The route `/admin/jobs/scheduled` is a fixed segment. It wins over `/admin/jobs/:id`. A test proves it.
16. **`GET /admin/jobs/scheduled/:name/runs?limit=`.** Newest first. Default 50, at most 200, a bigger value is cut to 200. 404 for a name that is not registered.
    A row: `started_at`, `finished_at`, `duration_ms`, `status`, `note`, `skipped_passes`.
17. **Admin only, read only, no MFA.** The routes sit in the `/admin` group. OpenAPI paths and schemas are added to `ApiDoc`.
    `docs/openapi.json` is regenerated (the drift test keeps it in step).
18. **`GET /admin/jobs` stays as is.** The page shows it as the second section, "One-off jobs".

### Web

19. **The Jobs page has two sections.** **call**
    - "Scheduled jobs": columns Job (name and description), Schedule, Last run, Next run, Status, Stale. The Run now column and the New job button go.
      A stale job shows a "stale" pill (sell tone) and its row is first. The Next run cell of a stale job says "overdue" with the time.
      A click on a row selects it. The selected job's runs show below (time, status, duration, note, idle passes before).
    - "One-off jobs": the existing `useJobs()` data (kind label, subject, started by, status, started, duration).
20. **The sample badge goes from this page.** `sampleJobs`, `JobsSource`, `ScheduledJob`, `JobRun` and `JobStatus` leave `sampleFeeds.ts`.
    `sampleEvents` and its badge stay: the Events page is still sample.
21. **Pure helpers, tested without a DOM.** New `clients/web/src/scheduledJobs.ts` has the formatting and sorting. The page only renders.
    A non-admin gets 403 from the API. The page shows "Admin only" and no table.
22. **shadcn/ui and the app theme only.** Same `Table`, `Section`, `Pill`, `Button` as today.

## Approaches

| | Choice | Why not the other |
|---|---|---|
| Where state lives | memory plus `job_run` rows (chosen) | Table only: an idle pass every 5 s would write 17 000 rows a day for nothing. |
| Idle passes | counted in memory, not stored (chosen) | A row for each pass: noise, write load on the hot path. |
| "Running" | memory only (chosen) | A row at start and an update at end: two writes, half rows after a crash. |
| Writing | bounded channel and one writer (chosen) | A write in the loop: a slow DB slows an order-path helper loop. |
| Stale rule | no pass in 3 periods (min 60 s) for interval jobs, run over 1 h late for daily jobs, never for event jobs (chosen) | Since the last stored row: every quiet loop would look dead. |
| Job list | loops register when they start (chosen) | A static catalog: shows jobs that do not run, and cannot show a dead one differently. |
| `kafka_outbox`, `reconciler` | not jobs | They are bridges tied to a connection. A fake "pass" per message is noise. |

## Risks

- A loop whose pass is longer than its stale limit (a venue call) shows as stale. That is a true signal.
  A daily job with a retry (`ibkr_instrument_refresh`) counts each attempt as a pass.
- A dead `order_recon` is not flagged: an event job is never stale. The connection status pages show a dead venue session.
- A loop edited later and not wrapped is missing from the page. The architecture note says "new loop: register and wrap".
- Memory state is lost at a restart. The stored rows stay. `last_pass_at` starts empty and the stale grace restarts.

## Steps and release points

Plan tasks 1 to 3 give the registry, the table and the API (no loop is wired, the list is empty).
Tasks 4 and 5 wire the loops. Task 6 is the web page. Task 7 is the docs.
Each release point works without the later ones.
