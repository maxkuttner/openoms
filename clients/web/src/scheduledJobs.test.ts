import { test } from "node:test";
import assert from "node:assert/strict";
import type { ScheduledJob } from "./api/jobs.ts";
import { durationLabel, idleLabel, jobTone, statusTone, nextRunLabel, sortJobs, staleCount } from "./scheduledJobs.ts";

const job = (o: Partial<ScheduledJob>): ScheduledJob => ({
  name: "a", description: "", schedule: "every 30 s", status: "ok", stale: false, passes_since_last_run: 0,
  last_pass_at: null, last_run: null, next_expected_at: "2026-12-09T10:00:30Z", period_seconds: 30, ...o,
});
const fmt = (iso: string) => `@${iso}`;

test("sorts_stale_first", () => {
  const sorted = sortJobs([job({ name: "c" }), job({ name: "b", status: "failed" }), job({ name: "z", stale: true }), job({ name: "a", stale: true })]);
  assert.deepEqual(sorted.map((j) => j.name), ["a", "z", "b", "c"]);
});
test("tone_follows_status_and_stale", () => {
  assert.equal(jobTone(job({ stale: true })), "sell");
  assert.equal(jobTone(job({ status: "failed" })), "sell");
  assert.equal(jobTone(job({ status: "running" })), "warn");
  assert.equal(jobTone(job({})), "buy");
  assert.equal(jobTone(job({ status: "unknown" })), "muted");
});
test("next_run_says_overdue_for_a_stale_job", () => {
  const now = new Date("2026-12-09T10:00:00Z");
  assert.equal(nextRunLabel(job({ next_expected_at: null }), now, fmt), "on event");
  assert.equal(nextRunLabel(job({}), now, fmt), "@2026-12-09T10:00:30Z");
  assert.equal(nextRunLabel(job({ stale: true }), now, fmt), "overdue since @2026-12-09T10:00:30Z");
  // Late by more than one period, not yet flagged stale.
  assert.equal(nextRunLabel(job({ next_expected_at: "2026-12-09T09:59:00Z" }), now, fmt), "overdue since @2026-12-09T09:59:00Z");
  // Late by less than one period.
  assert.equal(nextRunLabel(job({ next_expected_at: "2026-12-09T09:59:45Z" }), now, fmt), "@2026-12-09T09:59:45Z");
});
test("duration_labels", () => {
  assert.equal(durationLabel(null), "—");
  assert.equal(durationLabel(120), "120 ms");
  assert.equal(durationLabel(1400), "1.4 s");
  assert.equal(durationLabel(125000), "2 min 5 s");
});
test("idle_label_singular_and_plural", () => {
  assert.equal(idleLabel(0), "");
  assert.equal(idleLabel(1), "1 idle pass before");
  assert.equal(idleLabel(412), "412 idle passes before");
});
test("stale_count", () => assert.equal(staleCount([job({ stale: true }), job({}), job({ stale: true })]), 2));
test("status_tone_mutes_unknown", () => {
  assert.equal(statusTone("ok"), "buy");
  assert.equal(statusTone("failed"), "sell");
  assert.equal(statusTone("weird"), "muted");
});
