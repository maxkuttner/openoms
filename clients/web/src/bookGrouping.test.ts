import { test } from "node:test";
import assert from "node:assert/strict";
import { decimals, groupBook, groupSteps, latchTick } from "./bookGrouping.ts";

const book = {
  bids: [{ price: 100.7, size: 1 }, { price: 100.2, size: 2 }, { price: 99.9, size: 3 }],
  asks: [{ price: 101.1, size: 1 }, { price: 101.8, size: 2 }, { price: 102.0, size: 4 }],
};

test("groups_bids_down_and_asks_up", () => {
  const g = groupBook(book, 1, "base");
  assert.deepEqual(g.bids.map((l) => [l.price, l.size]), [[100, 3], [99, 3]]);
  assert.deepEqual(g.asks.map((l) => [l.price, l.size]), [[102, 7]]);
});

test("cumulative_totals_and_spread", () => {
  const g = groupBook(book, 0.1, "base");
  assert.deepEqual(g.bids.map((l) => l.total), [1, 3, 6]);
  assert.deepEqual(g.asks.map((l) => l.total), [1, 3, 7]);
  assert.ok(Math.abs(g.spread! - 0.4) < 1e-9);
  assert.ok(Math.abs(g.spreadPct! - (0.4 / 100.9) * 100) < 1e-9);
});

test("quote_side_multiplies_by_price", () => {
  const g = groupBook({ bids: [{ price: 10, size: 2 }], asks: [{ price: 11, size: 3 }] }, 1, "quote");
  assert.equal(g.bids[0].size, 20);
  assert.equal(g.asks[0].size, 33);
  assert.equal(g.asks[0].total, 33);
});

test("empty side gives null spread", () => {
  const g = groupBook({ bids: [], asks: [{ price: 1, size: 1 }] }, 1, "base");
  assert.equal(g.spread, null);
  assert.equal(g.spreadPct, null);
});

test("steps_are_tick_multiples", () => {
  assert.deepEqual(groupSteps(0.01), [0.01, 0.02, 0.05, 0.1, 0.5, 1]);
  assert.deepEqual(groupSteps(1), [1, 2, 5, 10, 50, 100]);
});

test("tick_latch_keeps_the_finest_tick_and_never_coarsens", () => {
  assert.equal(latchTick(null, 0.01), 0.01);
  assert.equal(latchTick(0.01, 0.1), 0.01);
  assert.equal(latchTick(0.1, 0.001), 0.001);
});

test("decimals handle 1e-8 and grouping stays exact on large price/step ratios", () => {
  assert.equal(decimals(1e-8), 8);
  assert.equal(decimals(0.05), 2);
  const g = groupBook({ bids: [{ price: 67890.12345678, size: 1 }], asks: [{ price: 67890.12345679, size: 1 }] }, 1e-8, "base");
  assert.equal(g.bids[0].price, 67890.12345678);
  assert.equal(g.asks[0].price, 67890.12345679);
});
