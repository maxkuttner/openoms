import { test } from "node:test";
import assert from "node:assert/strict";
import { ema, sma, vwap } from "./indicators.ts";
import { sessionKey } from "./chartBars.ts";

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

test("vwap_resets_at_venue_session_open", () => {
  // CME: opens 17:00 Chicago (CST = UTC-6 in December) and crosses 00:00 UTC; Dec 1 2026 is a Tuesday
  const key = sessionKey({ tz: "America/Chicago", open: "17:00", close: "16:00" });
  const at = (day: number, h: number) => Date.UTC(2026, 11, day, h) / 1000;
  const out = vwap([
    k(at(1, 22), 10, 10, 10, 1), // 16:00 local: the previous session
    k(at(1, 23), 20, 20, 20, 1), // 17:00 local: the new session opens
    k(at(2, 0), 40, 40, 40, 1), // 00:00 UTC, 18:00 local: same session, no reset
    k(at(2, 21), 30, 30, 30, 1), // 15:00 local: still that session
    k(at(2, 23), 5, 5, 5, 1), // 17:00 local: next session
  ], key);
  assert.deepEqual(out, [10, 20, 30, 30, 5]);
});

test("no_session_resets_per_utc_day", () => {
  const key = sessionKey(null);
  assert.equal(key(86400 * 2 + 5), key(86400 * 2 + 80000));
  assert.notEqual(key(86400 * 2 + 5), key(86400 * 3));
});
