import { test } from "node:test";
import assert from "node:assert/strict";
import type { ScheduledJob } from "./api/jobs.ts";
import {agoLabel, dueLabel, durationLabel, idleLabel, jobStatus, statusRank, statusTone} from "./scheduledJobs.ts";

const job = (o: Partial<ScheduledJob>): ScheduledJob => ({
  name: "a", title: "A", description: "", schedule: "every 30 s", status: "ok", stale: false, passes_since_last_run: 0,
  last_pass_at: null, last_run: null, next_expected_at: "2026-12-09T10:00:30Z", period_seconds: 30, ...o,
});
const fmt = (iso: string) => `@${iso}`;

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
test("status_tone_mutes_unknown", () => {
  assert.equal(statusTone("ok"), "buy");
  assert.equal(statusTone("failed"), "sell");
  assert.equal(statusTone("weird"), "muted");
});

test("job_status_merges_stale", () => {
  assert.equal(jobStatus({ stale: true, status: "ok" }), "stale");
  assert.equal(jobStatus({ stale: false, status: "unknown" }), "never run");
  assert.equal(jobStatus({ stale: false, status: "failed" }), "failed");
  assert.ok(statusRank("stale") < statusRank("failed") && statusRank("failed") < statusRank("ok"));
});

test("relative_labels", () => {
  const now = new Date("2026-12-22T10:00:00Z");
  assert.equal(agoLabel("2026-12-22T09:57:00Z", now), "3 min ago");
  assert.equal(agoLabel("2026-12-22T09:59:58Z", now), "just now");
  assert.equal(agoLabel(null, now), "never");
  assert.equal(dueLabel({ next_expected_at: "2026-12-22T10:00:25Z", schedule: "every 30 s" }, now), "in 25 s");
  assert.equal(dueLabel({ next_expected_at: "2026-12-22T09:58:00Z", schedule: "every 30 s" }, now), "overdue 2 min");
  assert.equal(dueLabel({ next_expected_at: "2026-12-22T09:59:55Z", schedule: "every 30 s" }, now), "now");
  assert.equal(dueLabel({ next_expected_at: null, schedule: "on event" }, now), "on event");
});
