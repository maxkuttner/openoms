import { test } from "node:test";
import assert from "node:assert/strict";
import { byExpiry, ivAt, ivRange, surfaceGrid, termStructure, type IvPoint } from "./volSurface.ts";

const NOW = new Date("2026-01-02T15:00:00Z");
const near = (actual: number | null, expected: number) =>
  assert.ok(actual !== null && Math.abs(actual - expected) < 1e-12, `${actual} is not ${expected}`);

let next = 1;
function pt(expiry: string, strike: number, kind: "CALL" | "PUT", iv: number, spot = 100): IvPoint {
  return {
    instrument_id: next++, expiry, expires_at: `${expiry}T21:00:00Z`, strike, kind, iv, from: "mid",
    spot, delayed: false, observed_at: "2026-01-02T14:59:00Z",
  };
}

const POINTS = [
  pt("2026-02-20", 90, "PUT", 0.30), pt("2026-02-20", 100, "PUT", 0.24), pt("2026-02-20", 100, "CALL", 0.22),
  pt("2026-02-20", 110, "CALL", 0.21),
  pt("2026-01-16", 95, "PUT", 0.28), pt("2026-01-16", 105, "CALL", 0.24, 101),
];

test("points group by expiry, nearest first, a strike on both sides averaged", () => {
  const e = byExpiry(POINTS, NOW);
  assert.deepEqual(e.map((x) => x.expiry), ["2026-01-16", "2026-02-20"]);
  assert.deepEqual(e[1].strikes.map((s) => s.strike), [90, 100, 110]);
  e[1].strikes.forEach((s, i) => near(s.iv, [0.30, 0.23, 0.21][i]));
  assert.equal(e[0].days, 14.25, "Jan 2 15:00 to Jan 16 21:00 UTC");
  assert.equal(e[0].spot, 100.5, "median of the expiry's spots");
});

test("IV interpolates linearly between strikes and is null outside them", () => {
  const feb = byExpiry(POINTS, NOW)[1];
  near(ivAt(feb, 100), 0.23);
  assert.ok(Math.abs(ivAt(feb, 95)! - 0.265) < 1e-12);
  assert.equal(ivAt(feb, 85), null);
  assert.equal(ivAt(feb, 111), null);
  near(ivAt(feb, 111, 2), 0.21);
});

test("the term structure is each expiry's IV at its spot", () => {
  const t = termStructure(byExpiry(POINTS, NOW));
  assert.equal(t.length, 2);
  assert.ok(Math.abs(t[0].atmIv - (0.28 + (0.24 - 0.28) * (5.5 / 10))) < 1e-12, "100.5 between 95 and 105");
  near(t[1].atmIv, 0.23);
});

test("an expiry whose strikes do not straddle the spot has no term point", () => {
  const t = termStructure(byExpiry([pt("2026-03-20", 110, "CALL", 0.2), pt("2026-03-20", 120, "CALL", 0.19)], NOW));
  assert.deepEqual(t, []);
});

test("the surface reads each moneyness column off its expiry's strikes", () => {
  const rows = surfaceGrid(byExpiry(POINTS, NOW), [0.9, 1, 1.1, 1.2]);
  near(rows[1].cells[0], 0.30);
  near(rows[1].cells[1], 0.23);
  near(rows[1].cells[2], 0.21);
  assert.equal(rows[1].cells[3], null);
  assert.equal(rows[0].cells[0], null, "90.45 is more than 2.5 % of the spot below the 95 put");
  near(surfaceGrid(byExpiry(POINTS, NOW), [1.12])[1].cells[0]!, 0.21); // 112 reads the 110 call
  const [lo, hi] = ivRange(rows)!;
  near(lo, 0.21);
  near(hi, 0.30);
  assert.equal(ivRange([]), null);
});
