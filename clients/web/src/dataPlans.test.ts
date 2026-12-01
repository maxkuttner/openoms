import { test } from "node:test";
import assert from "node:assert/strict";
import { planLine } from "./dataPlans.ts";

const now = new Date("2026-12-01T12:00:00Z");
const at = (ms: number) => new Date(now.getTime() - ms).toISOString();

test("planLine: source words", () => {
  assert.equal(planLine({ label: "Algo Trader Plus", source: "detected", checked_at: at(120_000) }, now), "Algo Trader Plus · detected 2 min ago");
  assert.equal(planLine({ label: "NASDAQ Total View", source: "observed", checked_at: at(120_000) }, now), "NASDAQ Total View · observed 2 min ago");
  assert.equal(planLine({ label: "Basic", source: "manual", checked_at: at(120_000) }, now), "Basic · set manually 2 min ago");
});

test("planLine: ages", () => {
  assert.equal(planLine({ label: "X", source: "detected", checked_at: at(12_000) }, now), "X · detected 12 s ago");
  assert.equal(planLine({ label: "X", source: "detected", checked_at: at(5 * 60_000) }, now), "X · detected 5 min ago");
  assert.equal(planLine({ label: "X", source: "detected", checked_at: at(3 * 3600_000) }, now), "X · detected 3 h ago");
});
