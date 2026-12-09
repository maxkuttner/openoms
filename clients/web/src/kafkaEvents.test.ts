import { test } from "node:test";
import assert from "node:assert/strict";
import { buildQuery, endpointLines, previewText, prettyPayload, queryFor, rowKey, sinceFromPreset, statusLabel, topicErrorText, topicLine } from "./kafkaEvents.ts";

test("buildQuery_skips_empty_and_all", () => {
  assert.equal(buildQuery({ topic: "all", key: "", q: "  ", since: undefined, limit: 200 }), "limit=200");
  assert.equal(buildQuery({ topic: "oms.fills", key: "ord-1" }), "topic=oms.fills&key=ord-1");
});
test("buildQuery_encodes_text", () => {
  assert.equal(buildQuery({ q: "a b&c" }), "q=a+b%26c");
});
test("sinceFromPreset_any_is_undefined", () => assert.equal(sinceFromPreset("any", new Date()), undefined));
test("sinceFromPreset_1h_is_an_hour_before_now", () => {
  assert.equal(sinceFromPreset("1h", new Date("2026-12-09T12:00:00Z")), "2026-12-09T11:00:00.000Z");
});
test("previewText_cuts_long_payloads", () => {
  const s = previewText("x".repeat(200), 10);
  assert.equal(s.length, 10);
  assert.ok(s.endsWith("…"));
});
test("previewText_compacts_json", () => assert.equal(previewText({ a: 1, b: [2] }), '{"a":1,"b":[2]}'));
test("prettyPayload_indents_json_and_keeps_text", () => {
  assert.equal(prettyPayload({ a: 1 }), '{\n  "a": 1\n}');
  assert.equal(prettyPayload("plain"), "plain");
});
test("rowKey_is_unique_per_partition_and_offset", () => {
  const a = rowKey({ topic: "t", partition: 0, offset: 5 });
  assert.notEqual(a, rowKey({ topic: "t", partition: 1, offset: 5 }));
  assert.notEqual(a, rowKey({ topic: "t", partition: 0, offset: 6 }));
});
test("endpointLines_never_print_a_missing_value_as_undefined", () => {
  const lines = endpointLines({ configured: false, checked_at: "x" });
  assert.ok(lines.every((l) => !l.value.includes("undefined") && !l.value.includes("null")));
});
test("topicLine_shows_partitions_and_watermarks", () => {
  const t = { kind: "fills", topic: "oms.fills", partitions: [{ partition: 0, low: 0, high: 1000 }, { partition: 1, low: 0, high: 204 }] };
  assert.equal(topicLine(t), "oms.fills  2 partitions  low 0 / high 1204");
});
test("not_configured_summary", () => assert.equal(statusLabel({ configured: false }).text, "Not configured"));
test("unreachable_summary", () => {
  assert.equal(statusLabel({ configured: true, reachable: false }).text, "Unreachable");
  assert.equal(statusLabel({ configured: true, reachable: true }).text, "Connected");
});
test("queryFor_sets_the_time_from_now_on_each_call", () => {
  const f = { topic: "all", key: "", q: "", preset: "15m", limit: 200 };
  assert.equal(queryFor(f, new Date("2026-12-09T12:00:00Z")), "since=2026-12-09T11%3A45%3A00.000Z&limit=200");
  assert.equal(queryFor(f, new Date("2026-12-09T13:00:00Z")), "since=2026-12-09T12%3A45%3A00.000Z&limit=200");
});
test("topicErrorText_skips_an_empty_topic", () => {
  assert.equal(topicErrorText({ topic: "", error: "timed out" }), "timed out");
  assert.equal(topicErrorText({ topic: "oms.fills", error: "boom" }), "oms.fills: boom");
});
test("statusLabel_configured_without_reachable_is_unreachable", () => assert.equal(statusLabel({ configured: true }).text, "Unreachable"));
test("topicLine_with_no_partitions", () => assert.equal(topicLine({ kind: "fills", topic: "t", partitions: [] }), "t  0 partitions  low 0 / high 0"));
test("buildQuery_skips_zero_limit", () => assert.equal(buildQuery({ limit: 0 }), ""));
