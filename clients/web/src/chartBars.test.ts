import { test } from "node:test";
import assert from "node:assert/strict";
import {
  barBucket, dailyBucket, foldLive, mergeNewest, mergeOlder, orderLines, positionLines, reloadOnReconnect, sessionDate, utcDay, type Live,
} from "./chartBars.ts";

const c = (time: number, o: number, h: number, l: number, cl: number, volume = 1) => ({ time, open: o, high: h, low: l, close: cl, volume });
const none: Live = { bucket: -1, minutes: new Map() };

test("bucket_of_minute_sizes_aligns_to_utc", () => {
  assert.equal(barBucket(3 * 3600 + 7 * 60 + 5, "5m"), 3 * 3600 + 5 * 60);
  assert.equal(barBucket(5 * 3600 + 59, "4h"), 4 * 3600);
  assert.equal(barBucket(86400 + 5, "1D"), 86400);
});

test("fold_live_builds_a_new_candle_from_minutes", () => {
  const a = foldLive(c(0, 1, 1, 1, 1), none, c(300, 10, 12, 9, 11, 2), "5m")!;
  assert.deepEqual(a.candle, c(300, 10, 12, 9, 11, 2));
  const b = foldLive(c(0, 1, 1, 1, 1), a.live, c(360, 11, 15, 11, 14, 3), "5m")!;
  assert.deepEqual(b.candle, c(300, 10, 15, 9, 14, 5));
});

test("fold_live_repeating_a_minute_replaces_it", () => {
  const a = foldLive(undefined, none, c(60, 10, 12, 9, 11, 2), "5m")!;
  const b = foldLive(undefined, a.live, c(60, 10, 13, 9, 12, 4), "5m")!;
  assert.deepEqual(b.candle, c(0, 10, 13, 9, 12, 4));
});

test("fold_live_extends_the_history_candle_it_falls_in", () => {
  const base = c(0, 5, 8, 4, 6, 10);
  const r = foldLive(base, none, c(120, 6, 9, 3, 7, 1), "5m")!;
  assert.deepEqual(r.candle, c(0, 5, 9, 3, 7, 10));
});

test("fold_live_ignores_a_bar_older_than_history", () => {
  assert.equal(foldLive(c(600, 1, 1, 1, 1), none, c(60, 1, 1, 1, 1), "5m"), null);
});

test("fold_live_daily_updates_the_last_candle_or_opens_the_next", () => {
  const base = c(86400, 5, 8, 4, 6);
  assert.equal(foldLive(undefined, none, c(90000, 1, 1, 1, 1), "1D"), null);
  assert.equal(foldLive(base, none, c(60, 1, 1, 1, 1), "1D"), null, "older than history");
  const r = foldLive(base, none, c(86400 + 60, 6, 9, 3, 7), "1D")!;
  assert.equal(r.candle.time, 86400);
  assert.equal(r.candle.close, 7);
  assert.equal(r.candle.high, 9);
  assert.equal(r.opened, false);
  // the next session: a new candle of its own minutes, reported so history reloads
  const next = foldLive(base, none, c(86400 * 2 + 60, 1, 2, 1, 2), "1D")!;
  assert.deepEqual([next.candle.time, next.candle.open, next.opened], [86400 * 2, 1, true]);
});

test("fold_live_monthly_uses_the_calendar_month", () => {
  const feb = Date.UTC(2026, 1, 1) / 1000;
  const r = foldLive(c(feb, 1, 1, 1, 1), none, c(feb + 27 * 86400, 2, 2, 2, 2), "1M")!;
  assert.equal(r.candle.close, 2);
  const mar = foldLive(c(feb, 1, 1, 1, 1), none, c(feb + 28 * 86400, 2, 2, 2, 2), "1M")!;
  assert.deepEqual([mar.candle.time, mar.opened], [Date.UTC(2026, 2, 1) / 1000, true]);
});

test("daily_buckets_follow_the_epoch_monday_and_month", () => {
  const d = (y: number, m: number, day: number) => Date.UTC(y, m - 1, day) / 1000;
  assert.equal(dailyBucket(d(2026, 12, 3), "1W"), d(2026, 11, 30), "Thursday → Monday");
  assert.equal(dailyBucket(d(2026, 11, 30), "1W"), d(2026, 11, 30));
  assert.equal(dailyBucket(d(1970, 1, 6), "3D"), d(1970, 1, 4));
  assert.equal(dailyBucket(d(2026, 12, 31), "1M"), d(2026, 12, 1));
  assert.equal(dailyBucket(d(2026, 12, 31) + 0, "1D"), d(2026, 12, 31));
});

test("session_date_is_the_trade_date", () => {
  const at = (iso: string) => Date.parse(iso) / 1000;
  const day = (iso: string) => Date.parse(iso + "T00:00:00Z") / 1000;
  assert.equal(sessionDate(null)(at("2026-12-01T23:30:00Z")), day("2026-12-01"), "24/7: the UTC day");
  const nyse = sessionDate({ tz: "America/New_York", open: "09:30", close: "16:00" });
  assert.equal(nyse(at("2026-12-01T20:59:00Z")), day("2026-12-01"));
  // CME: opens 17:00 Chicago the evening before and trades for the next date
  const cme = sessionDate({ tz: "America/Chicago", open: "17:00", close: "16:00" });
  assert.equal(cme(at("2026-12-01T23:30:00Z")), day("2026-12-02"), "17:30 Chicago trades for tomorrow");
  assert.equal(cme(at("2026-12-01T15:00:00Z")), day("2026-12-01"));
});

test("reload_on_a_reconnect_not_the_first_open", () => {
  assert.equal(reloadOnReconnect(1), false);
  assert.equal(reloadOnReconnect(2), true);
});

test("merge_older_prepends_and_dedupes", () => {
  const cur = [c(30, 1, 1, 1, 1), c(40, 1, 1, 1, 1)];
  const { bars, added } = mergeOlder(cur, [c(10, 1, 1, 1, 1), c(20, 1, 1, 1, 1), c(30, 9, 9, 9, 9)]);
  assert.deepEqual(bars.map((b) => b.time), [10, 20, 30, 40]);
  assert.equal(bars[2].close, 1);
  assert.equal(added, 2);
  assert.equal(mergeOlder(cur, [c(30, 1, 1, 1, 1)]).added, 0);
});

test("utc_day_session", () => assert.equal(utcDay(86400 * 3 + 5), 86400 * 3));

const ord = (o: Partial<{ instrument_id: string; side: string; status: string; limit_price: number | null; leaves_qty: number }>) =>
  ({ instrument_id: "7", side: "buy", status: "working", limit_price: 100, leaves_qty: 2, ...o });

test("order_lines_open_limit_orders_of_this_listing", () => {
  const rows = [ord({}), ord({ side: "sell", limit_price: 110.5, leaves_qty: 1 }), ord({ instrument_id: "8" }),
    ord({ status: "filled" }), ord({ limit_price: null }), ord({ leaves_qty: 0 })];
  assert.deepEqual(orderLines(rows, 7), [
    { price: 100, title: "BUY 2 @ 100", side: "buy" },
    { price: 110.5, title: "SELL 1 @ 110.5", side: "sell" },
  ]);
});

const p = (portfolio_id: string, net_qty: number, avg_cost: number, instrument_id = "7") => ({ portfolio_id, instrument_id, net_qty, avg_cost });

test("position_line_is_the_weighted_average_entry", () => {
  assert.deepEqual(positionLines([p("a", 1, 100), p("b", 3, 200), p("a", 5, 1, "8")], 7), [{ price: 175, title: "Entry 4" }]);
  assert.deepEqual(positionLines([p("a", 0, 100)], 7), []);
  assert.deepEqual(positionLines([], 7), []);
});

test("position_lines_do_not_blend_long_and_short_portfolios", () => {
  assert.deepEqual(positionLines([p("a", 2, 100), p("b", -3, 120)], 7), [
    { price: 100, title: "Entry 2" },
    { price: 120, title: "Entry -3" },
  ]);
});

test("merge_newest_keeps_paged_older_bars", () => {
  const cur = [c(10, 1, 1, 1, 1), c(20, 1, 1, 1, 1), c(30, 1, 1, 1, 1)];
  const out = mergeNewest(cur, [c(20, 2, 2, 2, 2), c(30, 2, 2, 2, 2), c(40, 2, 2, 2, 2)]);
  assert.deepEqual(out.map((b) => [b.time, b.close]), [[10, 1], [20, 2], [30, 2], [40, 2]]);
  assert.deepEqual(mergeNewest([], [c(5, 1, 1, 1, 1)]).map((b) => b.time), [5]);
  assert.deepEqual(mergeNewest(cur, []).map((b) => b.time), [10, 20, 30]);
  // a live candle newer than the reload (the open period) stays
  assert.deepEqual(mergeNewest([...cur, c(50, 3, 3, 3, 3)], [c(20, 2, 2, 2, 2), c(30, 2, 2, 2, 2)]).map((b) => b.time), [10, 20, 30, 50]);
});
