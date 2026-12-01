import { test } from "node:test";
import assert from "node:assert/strict";
import { ema, sma, vwap } from "./indicators.ts";

const k = (time: number, h: number, l: number, c: number, volume: number) => ({ time, open: c, high: h, low: l, close: c, volume });

test("sma_matches_hand_values", () => {
  assert.deepEqual(sma([1, 2, 3, 4, 5], 3), [null, null, 2, 3, 4]);
  assert.deepEqual(sma([1, 2], 3), [null, null]);
});

test("ema_seeds_with_sma", () => {
  // n=3 -> k = 0.5; seed = (1+2+3)/3 = 2; next = 4*0.5 + 2*0.5 = 3; then 5*0.5 + 3*0.5 = 4
  assert.deepEqual(ema([1, 2, 3, 4, 5], 3), [null, null, 2, 3, 4]);
});

test("vwap_resets_each_session", () => {
  const day = (t: number) => Math.floor(t / 100) * 100;
  const out = vwap([k(0, 10, 10, 10, 1), k(50, 20, 20, 20, 3), k(100, 5, 5, 5, 2), k(150, 5, 5, 5, 0)], day);
  assert.deepEqual(out, [10, 17.5, 5, 5]);
});

test("vwap_is_null_before_any_volume", () => {
  assert.deepEqual(vwap([k(0, 1, 1, 1, 0)], () => 0), [null]);
});
