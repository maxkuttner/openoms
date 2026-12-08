import { test } from "node:test";
import assert from "node:assert/strict";
import {
  canLoad, closeText, csvPath, feesText, fmtMoney, fmtOpt, isFinished, lastFinishedDay, lineNote, pnlClass, rangeCsvPath, rangeProblem, statementPath,
} from "./statements.ts";

const at = (s: string) => new Date(s);

test("lastFinishedDay is the UTC day before today", () => {
  assert.equal(lastFinishedDay(at("2026-12-08T12:00:00Z")), "2026-12-07");
  assert.equal(lastFinishedDay(at("2026-12-08T00:00:00Z")), "2026-12-07");
  assert.equal(lastFinishedDay(at("2026-12-07T23:59:59.999Z")), "2026-12-06");
  assert.equal(lastFinishedDay(at("2027-01-01T00:00:00Z")), "2026-12-31");
});
test("isFinished: yesterday yes, today and tomorrow no, junk no", () => {
  const now = at("2026-12-08T12:00:00Z");
  assert.ok(isFinished("2026-12-07", now));
  assert.ok(isFinished("2026-01-01", now));
  assert.ok(!isFinished("2026-12-08", now));
  assert.ok(!isFinished("2026-12-09", now));
  assert.ok(!isFinished("", now));
  assert.ok(!isFinished("2026-02-30", now));
  assert.ok(!isFinished("12/07/2026", now));
});
test("a late local time does not move the UTC day", () => {
  assert.ok(!isFinished("2026-12-08", at("2026-12-08T00:00:01Z")));
  assert.ok(isFinished("2026-12-08", at("2026-12-09T00:00:00Z")));
});
test("paths", () => {
  assert.equal(statementPath("p1", "2026-12-07"), "/portfolios/p1/statement?date=2026-12-07");
  assert.equal(csvPath("p1", "2026-12-07", "positions"), "/portfolios/p1/statement?date=2026-12-07&format=csv&section=positions");
  assert.equal(rangeCsvPath("p1", "fees", "2026-12-01", "2026-12-07"), "/portfolios/p1/exports/fees?from=2026-12-01&to=2026-12-07&format=csv");
});
test("csvPath encodes what it is given", () => {
  assert.equal(csvPath("p 1", "a&b", "fees"), "/portfolios/p 1/statement?date=a%26b&format=csv&section=fees");
});
test("rangeProblem", () => {
  const now = at("2026-12-08T12:00:00Z");
  assert.equal(rangeProblem("2026-12-01", "2026-12-07", now), null);
  assert.ok(rangeProblem("2026-12-01", "2026-12-08", now));
  assert.ok(rangeProblem("2026-12-05", "2026-12-01", now));
  assert.ok(rangeProblem("", "2026-12-01", now));
  assert.equal(rangeProblem("2025-12-06", "2026-12-07", now), "The range is at most 366 days.");
  assert.equal(rangeProblem("2025-12-07", "2026-12-07", now), null);
});
test("lineNote gives the reason, never a number", () => {
  const priced = { close_qty: 5, close_px: 10, unrealized_close: 1, total_pnl: 2, no_price_reason: null };
  assert.equal(lineNote(priced), "");
  assert.equal(lineNote({ ...priced, close_px: null, unrealized_close: null, total_pnl: null, no_price_reason: "no stored close for AAPL on 2026-12-07" }), "no stored close for AAPL on 2026-12-07");
  assert.equal(lineNote({ ...priced, close_px: null }), "no stored close");
  assert.equal(lineNote({ close_qty: 0, close_px: null, unrealized_close: null, total_pnl: null }), "");
});
test("fmtMoney has 2 decimals and the currency; a missing value is a dash, not 0", () => {
  assert.equal(fmtMoney(1234.5, "USD"), "1,234.50 USD");
  assert.equal(fmtMoney(-0.001, "USD"), "0.00 USD");
  assert.equal(fmtMoney(0, "EUR"), "0.00 EUR");
  assert.equal(fmtMoney(null, "USD"), "—");
  assert.equal(fmtMoney(undefined, "USD"), "—");
  assert.equal(fmtMoney(NaN, "USD"), "—");
  assert.equal(fmtOpt(null), "—");
  assert.equal(fmtOpt(0.1 + 0.2), "0.3");
});
test("closeText, pnlClass, feesText", () => {
  assert.equal(closeText("official_close", "2026-12-07"), "official close 2026-12-07");
  assert.equal(closeText(null, null), "");
  assert.equal(pnlClass(3), "text-buy");
  assert.equal(pnlClass(-3), "text-sell");
  assert.equal(pnlClass(0), "");
  assert.equal(pnlClass(null), "");
  assert.equal(feesText([["USD", 1.5], ["BNB", 0.01]]), "1.50 USD, 0.01 BNB");
  assert.equal(feesText([]), "none");
});
test("canLoad is off for today, a future day, no day and no portfolio", () => {
  const now = at("2026-12-08T12:00:00Z");
  assert.ok(canLoad("p1", "2026-12-07", now));
  assert.ok(!canLoad("p1", "2026-12-08", now));
  assert.ok(!canLoad("p1", "2026-12-09", now));
  assert.ok(!canLoad("p1", "", now));
  assert.ok(!canLoad(null, "2026-12-07", now));
});
test("a line with no close shows its reason and no 0.00", () => {
  const line = { close_qty: 5, close_px: null, unrealized_close: null, total_pnl: null, no_price_reason: "no stored close for AAPL" };
  assert.equal(lineNote(line), "no stored close for AAPL");
  for (const v of [line.close_px, line.unrealized_close, line.total_pnl]) assert.doesNotMatch(fmtMoney(v, "USD"), /0\.00/);
  assert.doesNotMatch(fmtOpt(line.close_px), /0/);
});
test("the csv path follows the open tab", () => {
  for (const s of ["summary", "positions", "trades", "fees"] as const) assert.match(csvPath("p1", "2026-12-07", s), new RegExp(`section=${s}$`));
});
