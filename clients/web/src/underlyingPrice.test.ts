import { test } from "node:test";
import assert from "node:assert/strict";
import { shortDate, underlyingRef } from "./underlyingPrice.ts";

const none = { bid: null, ask: null, liveLast: null, mark: null };
const closeMark = { price: 116.09, step: "close" as const, close_date: "2026-12-04" };

test("live_mid_wins_over_last_and_mark", () =>
  assert.deepEqual(underlyingRef({ bid: 100, ask: 102, liveLast: 99, mark: closeMark }), { price: 101, basis: "live mid" }));
test("a_one_sided_book_falls_to_last", () =>
  assert.deepEqual(underlyingRef({ ...none, bid: 100, liveLast: 99 }), { price: 99, basis: "live last" }));
test("zero_or_negative_sides_are_ignored", () => {
  assert.equal(underlyingRef({ ...none, bid: 0, ask: 5 }), null);
  assert.deepEqual(underlyingRef({ ...none, bid: -1, ask: 5, liveLast: 4 }), { price: 4, basis: "live last" });
});
test("last_wins_over_a_stored_mark", () =>
  assert.equal(underlyingRef({ ...none, liveLast: 120, mark: closeMark })?.basis, "live last"));
test("close_mark_is_used_with_its_date", () =>
  assert.deepEqual(underlyingRef({ ...none, mark: closeMark }), { price: 116.09, basis: "close 12-04" }));
test("non_close_mark_is_a_last_mark", () =>
  assert.deepEqual(underlyingRef({ ...none, mark: { price: 50, step: "last", close_date: null } }), { price: 50, basis: "last mark" }));
test("nothing_gives_null", () => {
  assert.equal(underlyingRef(none), null);
  assert.equal(underlyingRef({ ...none, mark: { price: null, step: null, close_date: null } }), null);
});
test("shortDate_drops_the_year", () => assert.equal(shortDate("2026-12-04"), "12-04"));
test("a_delayed_book_reads_delayed_mid", () =>
  assert.equal(underlyingRef({ ...none, bid: 100, ask: 102, delayed: true })?.basis, "delayed mid"));
test("a_live_bid_with_a_stored_mark_falls_to_the_mark", () =>
  assert.deepEqual(underlyingRef({ ...none, bid: 100, mark: closeMark }), { price: 116.09, basis: "close 12-04" }));

test("a_bar_close_is_labelled_bar_close_not_live_last", () =>
  assert.deepEqual(underlyingRef({ ...none, barClose: 98 }), { price: 98, basis: "bar close" }));
test("a_live_trade_beats_a_bar_close", () =>
  assert.deepEqual(underlyingRef({ ...none, liveLast: 99, barClose: 98 }), { price: 99, basis: "live last" }));
