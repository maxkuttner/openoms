import { test } from "node:test";
import assert from "node:assert/strict";
import { splitQty } from "./components/trading/splitQty.ts";

const w = (...ws: number[]) => ws.map((weight) => ({ weight }));

test("ts_split_matches_rust_vectors", () => {
  assert.deepEqual(splitQty(10, 1, w(1, 1, 1)), [4, 3, 3]);
  assert.deepEqual(splitQty(7, 1, w(5, 3, 2)), [4, 2, 1]);
  // Lot 10, total 1005, the third leg takes the rest.
  const legs = [{ weight: 1 }, { weight: 1 }, { weight: 1, residual: true }];
  const p = splitQty(1005, 10, legs);
  assert.equal(p.reduce((a, b) => a + b, 0), 1005);
  assert.deepEqual(p.map((x) => x % 10), [0, 0, 5]);
  // More vectors from split.rs.
  assert.deepEqual(splitQty(5, 10, [{ weight: 1 }, { weight: 1, residual: true }, { weight: 1 }]), [0, 5, 0]);
  assert.deepEqual(splitQty(5, 10, w(1, 1)), [5, 0]);
  assert.deepEqual(splitQty(1, 1, w(1, 1, 1)), [1, 0, 0]);
  assert.deepEqual(splitQty(100, null, w(30, 70)), [30, 70]);
  assert.deepEqual(splitQty(50, null, w(30, 70)), [15, 35]);
});

test("split_sums_exactly_and_rejects_bad_numbers", () => {
  const p = splitQty(1, null, w(1, 1, 1));
  assert.equal(Math.round(p.reduce((a, b) => a + b, 0) * 1e8), 1e8);
  assert.deepEqual(splitQty(3, null, []), []);
  assert.throws(() => splitQty(-1, null, w(1)), RangeError);
  assert.throws(() => splitQty(1, null, w(NaN)), RangeError);
});
