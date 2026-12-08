import { test } from "node:test";
import assert from "node:assert/strict";
import {
  EMPTY_ALGO, algoBody, curveNote, algoErrors, algoOffered, algoRefusalText, groupChildren, localInput,
  parentStatusLabel, progressLabel, quickEnd, sliceCount, slippageLabel, windowSecs, type AlgoForm,
} from "./algos.ts";

const NOW = new Date(2026, 11, 8, 10, 0, 0).getTime();
const at = (mins: number) => localInput(NOW + mins * 60000);
const form = (p: Partial<AlgoForm> = {}): AlgoForm => ({ ...EMPTY_ALGO, kind: "twap", end: at(60), ...p });

test("algoBody_builds_the_request_for_each_kind", () => {
  const twap = algoBody(form())!;
  assert.deepEqual(twap, {
    kind: "twap", start_at: undefined, end_at: new Date(NOW + 3600000).toISOString(),
    slice_secs: 60, participation: undefined, complete_at_end: false,
  });
  const vwap = algoBody(form({ kind: "vwap", start: at(5), sliceSecs: "120", completeAtEnd: true }))!;
  assert.equal(vwap.kind, "vwap");
  assert.equal(vwap.start_at, new Date(NOW + 5 * 60000).toISOString());
  assert.equal(vwap.slice_secs, 120);
  assert.equal(vwap.complete_at_end, true);
  assert.equal(vwap.participation, undefined);
  const pov = algoBody(form({ kind: "pov", percent: "10" }))!;
  assert.equal(pov.kind, "pov");
  assert.equal(pov.participation, 0.1);
});

test("algoBody_is_null_for_none", () => {
  assert.equal(algoBody(form({ kind: "none" })), null);
  assert.equal(algoBody(form({ end: "" })), null);
});

test("pov_percent_is_sent_as_a_fraction", () => {
  assert.equal(algoBody(form({ kind: "pov", percent: "10" }))!.participation, 0.1);
  assert.equal(algoBody(form({ kind: "pov", percent: "57" }))!.participation, 0.57);
  assert.equal(algoBody(form({ kind: "pov", percent: "50" }))!.participation, 0.5);
  assert.equal(algoBody(form({ kind: "pov", percent: "0.5" }))!.participation, 0.005);
});

test("algoErrors_match_the_server_rules", () => {
  assert.deepEqual(algoErrors(form(), NOW), []);
  assert.deepEqual(algoErrors(form({ kind: "none", end: "" }), NOW), []);
  assert.match(algoErrors(form({ end: "" }), NOW)[0], /end time/);
  // end before start
  assert.match(algoErrors(form({ start: at(30), end: at(20) }), NOW)[0], /after the start/);
  // end in the past
  assert.match(algoErrors(form({ start: at(-30), end: at(-5) }), NOW)[0], /in the future/);
  // window over 24 h, and exactly 24 h is fine
  assert.match(algoErrors(form({ end: at(24 * 60 + 1) }), NOW)[0], /at most 24 hours/);
  assert.deepEqual(algoErrors(form({ end: at(24 * 60) }), NOW), []);
  // slice under 10 s
  assert.match(algoErrors(form({ sliceSecs: "5" }), NOW)[0], /at least 10 seconds/);
  // fewer than 2 slices: 1 min window, 60 s slice
  assert.match(algoErrors(form({ end: at(1) }), NOW)[0], /at least 2 slices/);
  assert.deepEqual(algoErrors(form({ end: at(2) }), NOW), []);
  assert.match(algoErrors(form({ sliceSecs: "30.5" }), NOW)[0], /whole seconds/);
  // POV percent in (0, 50]
  assert.match(algoErrors(form({ kind: "pov" }), NOW)[0], /Enter a participation/);
  assert.match(algoErrors(form({ kind: "pov", percent: "0" }), NOW)[0], /above 0 and at most 50/);
  assert.match(algoErrors(form({ kind: "pov", percent: "51" }), NOW)[0], /above 0 and at most 50/);
  assert.deepEqual(algoErrors(form({ kind: "pov", percent: "50" }), NOW), []);
  // participation only for POV
  assert.match(algoErrors(form({ percent: "10" }), NOW)[0], /only for POV/);
  assert.match(algoErrors(form({ kind: "vwap", percent: "10" }), NOW)[0], /only for POV/);
});

test("window_and_slice_count", () => {
  assert.equal(windowSecs(form(), NOW), 3600);
  assert.equal(windowSecs(form({ start: at(30) }), NOW), 1800);
  assert.equal(sliceCount(form(), NOW), 60);
  assert.equal(sliceCount(form({ sliceSecs: "90" }), NOW), 40);
  assert.equal(sliceCount(form({ end: "" }), NOW), 0);
});

test("quick_end_picks", () => {
  assert.equal(quickEnd("15m", form({ end: "" }), NOW), at(15));
  assert.equal(quickEnd("1h", form({ end: "", start: at(10) }), NOW), at(70));
  const eod = quickEnd("eod", form({ end: "" }), NOW);
  assert.equal(eod, localInput(new Date(2026, 11, 8, 23, 59).getTime()));
});

test("groupChildren_nests_children_under_their_parent_and_keeps_orphans", () => {
  const row = (order_id: string, parent_order_id?: string, algo?: object) => ({ order_id, parent_order_id, algo });
  const rows = [
    row("c1", "p"), row("p", undefined, {}), row("x"), row("c2", "p"),
    row("leg", "roll"), // parent is not an algo
    row("orphan", "gone"), // parent not listed
  ];
  const g = groupChildren(rows);
  assert.deepEqual(g.map((x) => x.row.order_id), ["p", "x", "leg", "orphan"]);
  assert.deepEqual(g[0].children.map((c) => c.order_id), ["c1", "c2"]);
  assert.equal(g[1].children.length, 0);
  // children are not top-level rows: nothing is counted twice
  assert.equal(g.length + g[0].children.length, rows.length);
});

test("progressLabel_and_slippageLabel", () => {
  assert.equal(progressLabel({ progress: 0.4, filled_qty: 4 }, 10), "40% · 4 of 10");
  assert.equal(progressLabel({ progress: 0, filled_qty: 0 }, 10), "0% · 0 of 10");
  assert.equal(progressLabel({ progress: 1, filled_qty: 0.25 }, 0.25), "100% · 0.25 of 0.25");
  assert.equal(slippageLabel(12.5), "+12.5 bps");
  assert.equal(slippageLabel(-3), "-3.0 bps");
  assert.equal(slippageLabel(0), "0.0 bps");
  assert.equal(slippageLabel(null), "");
  assert.equal(slippageLabel(undefined), "");
  assert.equal(parentStatusLabel("armed", {}), "working");
  assert.equal(parentStatusLabel("armed", null), "armed");
  assert.equal(parentStatusLabel("partially_filled", {}), "partially_filled");
});

test("algo_is_not_offered_for_stop_trailing_or_block_orders", () => {
  const plain = { takeProfit: "", oco: false };
  assert.equal(algoOffered("market", plain, false), true);
  assert.equal(algoOffered("limit", plain, false), true);
  assert.equal(algoOffered("stop", plain, false), false);
  assert.equal(algoOffered("stop_limit", plain, false), false);
  assert.equal(algoOffered("trailing_stop", plain, false), false);
  assert.equal(algoOffered("limit", plain, true), false);
  assert.equal(algoOffered("limit", { takeProfit: "5", oco: false }, false), false);
  assert.equal(algoOffered("limit", { takeProfit: "", oco: true }, false), false);
});

test("refusals_get_a_hint", () => {
  assert.match(algoRefusalText("no volume data for this instrument"), /Use TWAP/);
  assert.match(algoRefusalText("vwap window must end inside one session"), /before the session closes/);
  assert.equal(algoRefusalText("something else"), "something else");
});

test("curveNote_names_the_source", () => {
  assert.match(curveNote("history"), /recent sessions/);
  assert.match(curveNote("default"), /built-in curve/);
});
