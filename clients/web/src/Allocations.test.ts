import { test } from "node:test";
import assert from "node:assert/strict";
import { blockChildren, csvPath, plannedText, portfoliosText, reportHref, reportRows, statusText, type Report } from "./allocations.ts";

const report: Report = {
  order_id: "o1", symbol: "BTCUSDT", side: "buy", mode: "percent", status: "done", filled_qty: 10, avg_px: 100.5,
  legs: [
    { portfolio_id: "a", portfolio_code: "KID-A", weight: 60, qty: 6, price: 100.5, notional: 603, fees: [{ currency: "USD", amount: 0.6 }] },
    { portfolio_id: "b", portfolio_code: "KID-B", weight: 40, qty: 4, price: 100.5, notional: 402, fees: [{ currency: "USD", amount: 0.4 }] },
  ],
  unsplit_fees: [{ currency: "BNB", amount: 0.01 }],
};

test("report_table_shows_children_and_total", () => {
  const rows = reportRows(report);
  assert.deepEqual(rows.map((r) => r.label), ["KID-A", "KID-B", "Total"]);
  assert.equal(rows[0].planned, "60 %");
  assert.equal(rows[0].qty, "6");
  assert.equal(rows[0].fees, "0.60 USD");
  const total = rows[2];
  assert.equal(total.total, true);
  assert.equal(total.qty, "10");
  assert.equal(total.price, "100.5");
  assert.equal(total.notional, "1005");
  assert.equal(total.fees, "1.00 USD");
  assert.equal(total.planned, "100 %");
});

test("total_is_exact_where_floats_drift", () => {
  const r: Report = { ...report, legs: [0.1, 0.2].map((q, i) => ({ ...report.legs[0], portfolio_id: `x${i}`, qty: q, weight: 1, notional: 0, fees: [] })) };
  assert.equal(reportRows(r)[2].qty, "0.3");
});

test("a_block_not_yet_allocated_shows_the_plan_and_dashes", () => {
  const r: Report = { ...report, status: "pending", legs: report.legs.map((l) => ({ ...l, qty: 0, price: 0, notional: 0, fees: [] })) };
  const rows = reportRows(r);
  assert.equal(rows[0].planned, "60 %");
  assert.equal(rows[0].qty, "0");
  assert.equal(rows[0].price, "—");
  assert.equal(rows[0].fees, "—");
});

test("failed_and_manual_reports_read_plainly", () => {
  assert.equal(statusText("failed"), "Failed");
  assert.equal(statusText("none"), "No plan (manual allocation)");
  assert.equal(plannedText("manual", 0), "—");
});

test("csv_button_calls_the_csv_url", () => {
  assert.equal(csvPath("o1"), "/orders/o1/allocation-report?format=csv");
  assert.equal(reportHref("o1"), "/allocations?order=o1");
});

test("blotter_marks_blocks_with_their_portfolio_count", () => {
  const m = blockChildren([{ order_id: "o1", symbol: "X", side: "buy", status: "filled", filled_qty: 1, children: 3 }]);
  assert.equal(m.get("o1"), 3);
  assert.equal(m.has("o2"), false);
  assert.equal(portfoliosText(1), "1 portfolio");
  assert.equal(portfoliosText(3), "3 portfolios");
});
