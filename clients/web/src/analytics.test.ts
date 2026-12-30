import { test } from "node:test";
import assert from "node:assert/strict";
import {
  analyticsContext, fundingSummary, keyFigures, periodsPerYear, ratePct, realisedVol, shownTab, workingCount,
} from "./analytics.ts";
import type { Candle } from "./marketData.ts";

const bar = (time: number, close: number, over: Partial<Candle> = {}): Candle => ({
  time, open: close, high: close + 1, low: close - 1, close, volume: 100, ...over,
});

test("the panel follows a strategy ticket, then the Options tab, then the listing's class", () => {
  assert.equal(analyticsContext({ strategyOpen: true, optionsTab: true, instrumentClass: "SPOT" }), "strategy");
  assert.equal(analyticsContext({ strategyOpen: false, optionsTab: true, instrumentClass: "SPOT" }), "options");
  assert.equal(analyticsContext({ strategyOpen: false, optionsTab: false, instrumentClass: "PERPETUAL" }), "perpetual");
  assert.equal(analyticsContext({ strategyOpen: false, optionsTab: false, instrumentClass: "FUTURE" }), "figures");
  assert.equal(analyticsContext({ strategyOpen: false, optionsTab: false, instrumentClass: null }), "figures", "class still loading");
});

test("a remembered tab is kept only where the context offers it", () => {
  assert.equal(shownTab("options", "surface"), "surface");
  assert.equal(shownTab("options", "funding"), "smile");
  assert.equal(shownTab("perpetual", null), "funding");
  assert.equal(shownTab("strategy", "smile"), "payoff");
});

test("realised volatility annualises the sample deviation of log returns", () => {
  // returns alternate +x and -x: mean 0, every return the same size
  const x = Math.log(1.01);
  const closes = [100, 101, 100, 101, 100];
  const sd = Math.sqrt((4 * x * x) / 3);
  assert.ok(Math.abs(realisedVol(closes, 252)! - sd * Math.sqrt(252)) < 1e-12);
  assert.equal(realisedVol([100, 101], 252), null, "one return is not enough");
  assert.equal(realisedVol([100, 0, 101], 252), null, "a zero close is skipped");
  assert.equal(periodsPerYear("CRYPTO"), 365);
  assert.equal(periodsPerYear("EQUITY"), 252);
});

test("key figures read the latest day, 30 returns and the loaded range", () => {
  const bars = Array.from({ length: 40 }, (_, i) => bar(i, 100 + (i % 2), i === 5 ? { high: 150 } : {}));
  const f = keyFigures(bars, 252);
  assert.deepEqual(f.day, { time: 39, high: 102, low: 100, volume: 100 });
  assert.deepEqual(f.range, { high: 150, low: 99, days: 40 });
  assert.ok(f.vol30! > 0);
  assert.deepEqual(keyFigures([], 252), { day: null, vol30: null, range: null });
});

test("funding shows the newest rate and the mean", () => {
  const s = fundingSummary([{ paid_at: "b", rate: 0.0003 }, { paid_at: "a", rate: 0.0001 }]);
  assert.equal(s!.latest.paid_at, "b");
  assert.ok(Math.abs(s!.mean - 0.0002) < 1e-15);
  assert.equal(fundingSummary([]), null);
  assert.equal(ratePct(0.0001), "0.0100%");
  assert.equal(ratePct(-0.00025), "-0.0250%");
});

test("working orders are this listing's unfinished ones", () => {
  const done = new Set(["filled", "canceled"]);
  const orders = [
    { instrument_id: "7", status: "working" }, { instrument_id: "7", status: "filled" },
    { instrument_id: "8", status: "working" }, { instrument_id: "7", status: "submitted" },
  ];
  assert.equal(workingCount(orders, 7, done), 2);
  assert.equal(workingCount([], 7, done), 0);
});
