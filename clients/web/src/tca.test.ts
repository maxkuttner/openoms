import { test } from "node:test";
import assert from "node:assert/strict";
import {
  benchmarkNote, tcaRangeProblem, bpsClass, bpsLabel, csvPath, groupLabel, groupRows, measuredCell, orderTcaView, reasonText, tcaPath,
} from "./tca.ts";
import type { OrderTca, TcaRow } from "./api/types.ts";

test("bpsLabel has a sign, one decimal and no sign on zero", () => {
  assert.equal(bpsLabel(12.34), "+12.3 bps");
  assert.equal(bpsLabel(-0.4), "-0.4 bps");
  assert.equal(bpsLabel(0), "0.0 bps");
  assert.equal(bpsLabel(0.04), "0.0 bps");
  assert.equal(bpsLabel(-0.04), "0.0 bps");
});
test("bpsLabel is empty for null, undefined and NaN", () => {
  assert.equal(bpsLabel(null), "");
  assert.equal(bpsLabel(undefined), "");
  assert.equal(bpsLabel(NaN), "");
});
test("a cost is sell-coloured, a saving buy-coloured, zero and missing plain", () => {
  assert.equal(bpsClass(5), "text-sell");
  assert.equal(bpsClass(-5), "text-buy");
  assert.equal(bpsClass(0), "");
  assert.equal(bpsClass(0.04), "");
  assert.equal(bpsClass(null), "");
});
test("tcaPath and csvPath carry the range, portfolio and group", () => {
  assert.equal(tcaPath({ group: "order" }), "/tca?group=order");
  assert.equal(tcaPath({}), "/tca?group=strategy");
  const p = { from: "2026-12-01", to: "2026-12-07", portfolioId: "a b", group: "portfolio" as const };
  assert.equal(tcaPath(p), "/tca?from=2026-12-01&to=2026-12-07&portfolio_id=a+b&group=portfolio");
  assert.equal(csvPath(p), `${tcaPath(p)}&format=csv`);
});
const row = (o: Partial<TcaRow>): TcaRow => ({ currency: "USD", orders: 2, measured_arrival: 2, measured_vwap: 2, arrival_bps: 1, vwap_bps: 2, ...o });
test("reasonText names each missing number", () => {
  assert.equal(reasonText(row({})), "");
  assert.match(reasonText(row({ arrival_bps: null })), /arrival/);
  assert.match(reasonText(row({ vwap_bps: null })), /VWAP/);
  assert.match(reasonText(row({ arrival_bps: null, vwap_bps: null })), /arrival.*VWAP/);
});
test("measuredCell shows the count next to the number, a dash for none", () => {
  assert.deepEqual(measuredCell(3, 2, 5), { text: "+3.0 bps", count: "2 / 5" });
  assert.deepEqual(measuredCell(null, 0, 5), { text: "—", count: "0 / 5" });
});
test("a null strategy key reads No strategy", () => {
  assert.equal(groupLabel(null), "No strategy");
  assert.equal(groupLabel(undefined), "No strategy");
  assert.equal(groupLabel("alpha"), "alpha");
});
test("groupRows keeps currencies apart and puts No strategy last", () => {
  const g = groupRows([
    row({ group: null, currency: "USD" }), row({ group: "b", currency: "USD" }), row({ group: "a", currency: "EUR" }), row({ group: "a", currency: "USD" }),
  ]);
  assert.deepEqual(g.map((x) => x.currency), ["EUR", "USD"]);
  assert.deepEqual(g[1].rows.map((r) => r.group ?? null), ["a", "b", null]);
});
test("orderTcaView tells measured, pending and not measured", () => {
  const t = { order_id: "o" } as OrderTca;
  assert.deepEqual(orderTcaView(t), { kind: "measured", tca: t });
  assert.deepEqual(orderTcaView({ status: "pending" }), { kind: "pending" });
  assert.deepEqual(orderTcaView({ status: "not_measured", reason: "no fills" }), { kind: "not_measured", reason: "no fills" });
  assert.deepEqual(orderTcaView({ status: "not_measured" }), { kind: "not_measured", reason: "not measured" });
});
test("benchmarkNote falls back when there is no reason", () => {
  assert.equal(benchmarkNote("no arrival price recorded"), "no arrival price recorded");
  assert.equal(benchmarkNote(null), "not measured");
});
test("tcaRangeProblem", () => {
  assert.equal(tcaRangeProblem("2026-12-01", "2026-12-07"), null);
  assert.equal(tcaRangeProblem("2026-12-01", "2026-12-01"), null);
  assert.ok(tcaRangeProblem("2026-12-08", "2026-12-07"));
  assert.ok(tcaRangeProblem("", "2026-12-07"));
  assert.ok(tcaRangeProblem("2025-12-06", "2026-12-07"));
  assert.equal(tcaRangeProblem("2025-12-07", "2026-12-07"), null);
});
