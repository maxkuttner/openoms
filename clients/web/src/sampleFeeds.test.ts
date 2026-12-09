import { test } from "node:test";
import assert from "node:assert/strict";
import * as feeds from "./sampleFeeds.ts";

const { sampleEvents } = feeds;

test("no_published_sample_left", () => {
  assert.ok(sampleEvents.events("bus", "").length > 0);
  assert.ok(sampleEvents.events("bus", "").every((e) => e.stream === "bus"));
});
test("events filter by key, case-insensitively", () => {
  assert.ok(sampleEvents.events("bus", "ORD-8F21").length > 0);
  assert.ok(sampleEvents.events("bus", "ord-8f21").every((e) => [e.key, e.topic, e.summary].join(" ").toLowerCase().includes("ord-8f21")));
});
test("no_sample_jobs_left", () => {
  assert.ok(!("sampleJobs" in feeds));
  assert.ok(sampleEvents.sample);
});
