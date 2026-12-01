import { test } from "node:test";
import assert from "node:assert/strict";
import { dataPlanMode, evidenceLine, levelWords, planLabel, planLine } from "./dataPlans.ts";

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

const view = (over: object) => ({ setting: "auto", plans: [], can_detect: false, resolved: [], ...over }) as never;
const row = { product: "P", venue: "V", level: "realtime", source: "observed", plan: null, reason: "", checked_at: "", evidence: null };

test("dataPlanMode: hidden, read-only or editable", () => {
  assert.equal(dataPlanMode(view({})), "hidden");
  assert.equal(dataPlanMode(view({ resolved: [row] })), "read-only");
  assert.equal(dataPlanMode(view({ plans: [{ id: "a", label: "A" }] })), "editable");
  assert.equal(dataPlanMode(view({ can_detect: true })), "editable");
});

test("levelWords", () => {
  assert.equal(levelWords("realtime"), "real-time");
  assert.equal(levelWords("other_market"), "other market");
  assert.equal(levelWords("none"), "not subscribed");
});

const plans = [{ id: "algo_trader_plus", label: "Algo Trader Plus (SIP)" }];

test("planLabel: the plan's label, else the level in words", () => {
  assert.equal(planLabel({ plan: "algo_trader_plus", level: "realtime" }, plans), "Algo Trader Plus (SIP)");
  assert.equal(planLabel({ plan: "gone", level: "realtime" }, plans), "real-time");
  assert.equal(planLabel({ plan: null, level: "delayed" }, plans), "delayed");
});

test("evidenceLine: what detection said beside a manual plan", () => {
  const e = { level: "realtime", source: "detected", plan: "algo_trader_plus", reason: "", checked_at: at(120_000) } as const;
  assert.equal(evidenceLine(e, plans, now), "detected: Algo Trader Plus (SIP) · 2 min ago");
  assert.equal(evidenceLine({ ...e, source: "observed", plan: null, level: "delayed" }, plans, now), "observed: delayed · 2 min ago");
});
