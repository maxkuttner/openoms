import { test } from "node:test";
import assert from "node:assert/strict";
import { emptyStream, headerQuote, marketStreamUrl, parseFrame, reduceFrame, watchMessage, MAX_WATCH } from "./marketStream.ts";

const trade = (i: number) => ({ p: 100 + i, s: 1, side: "buy", t: 1000 + i });

test("stream_keeps_last_50_trades_newest_first", () => {
  let s = emptyStream();
  s = reduceFrame(s, { type: "trades", items: Array.from({ length: 40 }, (_, i) => trade(i)) });
  s = reduceFrame(s, { type: "trades", items: Array.from({ length: 40 }, (_, i) => trade(40 + i)) });
  assert.equal(s.trades.length, 50);
  assert.equal(s.trades[0].p, 100 + 79);
  assert.equal(s.trades[49].p, 100 + 30);
});

test("status_note_surfaces", () => {
  const s = reduceFrame(emptyStream(), {
    type: "status", products: [], note: "No market data for this listing: set up a source",
  });
  assert.equal(s.status?.note, "No market data for this listing: set up a source");
});

test("book frame maps levels and flags", () => {
  const f = parseFrame(JSON.stringify({ type: "book", bids: [[1, 2]], asks: [[3, 4]], top_only: true, delayed: false, ts: 5 }));
  const s = reduceFrame(emptyStream(), f!);
  assert.deepEqual(s.book, { bids: [{ price: 1, size: 2 }], asks: [{ price: 3, size: 4 }], topOnly: true, delayed: false, ts: 5 });
});

test("bar frame becomes a candle; heartbeat and junk change nothing", () => {
  const f = parseFrame(JSON.stringify({ type: "bar", t: 60, o: 1, h: 3, l: 0.5, c: 2, v: null, origin: "built", product: "p" }));
  const s = reduceFrame(emptyStream(), f!);
  assert.deepEqual(s.bar, { time: 60, open: 1, high: 3, low: 0.5, close: 2, volume: 0, origin: "built", product: "p" });
  assert.equal(reduceFrame(s, { type: "heartbeat" }), s);
  assert.equal(parseFrame("nonsense"), null);
});

test("url carries the numeric instrument id", () => {
  assert.equal(marketStreamUrl({ protocol: "https:", host: "h" }, "", 7), "wss://h/market/stream?instrument_id=7");
});

test("header quote: stream beats marks, change vs prev close", () => {
  const marks = { instrument_id: 1, bid: 9, ask: 11, mid: 10, prev_close: 8, pct_change: null };
  let s = reduceFrame(emptyStream(), { type: "book", bids: [[99, 1]], asks: [[101, 1]], top_only: false, delayed: false, ts: 1 });
  s = reduceFrame(s, { type: "trades", items: [{ p: 110, s: 1, side: null, t: 1 }] });
  const q = headerQuote(marks, s);
  assert.deepEqual([q.last, q.bid, q.ask, q.changePct], [110, 99, 101, 1275]);
  const m = headerQuote(marks, emptyStream());
  assert.deepEqual([m.last, m.bid, m.ask, m.changePct], [10, 9, 11, 25]);
  assert.equal(headerQuote(null, emptyStream()).last, null);
  assert.equal(headerQuote({ ...marks, prev_close: null }, emptyStream()).changePct, null);
});

test("reconnect_clears_trades_and_book_but_keeps_status", () => {
  let s = reduceFrame(emptyStream(), { type: "status", products: [], note: "n" });
  s = reduceFrame(s, { type: "trades", items: [trade(1)] });
  s = reduceFrame(s, { type: "book", bids: [[1, 1]], asks: [[2, 1]], top_only: false, delayed: false, ts: 1 });
  s = reduceFrame(s, { type: "reconnect" });
  assert.deepEqual([s.trades, s.book, s.status?.note], [[], null, "n"]);
  assert.equal(s.opens, 1, "each open is counted, so the chart can reload after a later one");
  assert.equal(reduceFrame(s, { type: "reconnect" }).opens, 2);
});

test("ordering_is_enforced_whatever_the_server_sends", () => {
  let s = reduceFrame(emptyStream(), { type: "book", bids: [[1, 1], [3, 1], [2, 1]], asks: [[6, 1], [4, 1], [5, 1]], top_only: false, delayed: false, ts: 1 });
  assert.deepEqual(s.book!.bids.map((l) => l.price), [3, 2, 1]);
  assert.deepEqual(s.book!.asks.map((l) => l.price), [4, 5, 6]);
  s = reduceFrame(s, { type: "trades", items: [{ p: 1, s: 1, side: null, t: 10 }, { p: 2, s: 1, side: null, t: 30 }] });
  s = reduceFrame(s, { type: "trades", items: [{ p: 3, s: 1, side: null, t: 20 }] });
  assert.deepEqual(s.trades.map((t) => t.t), [30, 20, 10]);
});

test("status_session_surfaces", () => {
  const session = { tz: "America/Chicago", open: "17:00", close: "16:00" };
  assert.deepEqual(reduceFrame(emptyStream(), { type: "status", products: [], note: null, session }).status?.session, session);
  assert.equal(reduceFrame(emptyStream(), { type: "status", products: [], note: null, session: null }).status?.session, null);
});

test("quotes frames merge per id; a reconnect drops them", () => {
  const item = (id: number, bid: number | null) => ({ id, bid, ask: 2, last: null, delayed: false });
  let s = reduceFrame(emptyStream(), parseFrame(JSON.stringify({ type: "quotes", items: [item(1, 1), item(2, 1)] }))!);
  s = reduceFrame(s, { type: "quotes", items: [item(2, 1.5)] });
  assert.deepEqual(s.quotes[1], { bid: 1, ask: 2, last: null, delayed: false });
  assert.equal(s.quotes[2].bid, 1.5, "only changed ids arrive; the rest are kept");
  assert.deepEqual(reduceFrame(s, { type: "reconnect" }).quotes, {});
});

test("watch message carries at most the server's limit of ids", () => {
  assert.equal(watchMessage([3, 4]), '{"type":"watch","instrument_ids":[3,4]}');
  assert.equal(watchMessage([]), '{"type":"watch","instrument_ids":[]}');
  const many = Array.from({ length: 60 }, (_, i) => i);
  assert.equal(JSON.parse(watchMessage(many)).instrument_ids.length, MAX_WATCH);
  assert.equal(MAX_WATCH, 50);
});

test("quotes_frame_keeps_the_refusal_and_a_later_frame_clears_it", () => {
  const base = { bid: null, ask: null, last: null, delayed: false };
  const refused = { code: 354, message: "IBKR: no market data subscription" };
  let s = reduceFrame(emptyStream(), { type: "quotes", items: [{ id: 1, ...base, refused }] });
  assert.deepEqual(s.quotes[1].refused, refused);
  s = reduceFrame(s, { type: "quotes", items: [{ id: 1, ...base, last: 2, refused: null }] });
  assert.equal(s.quotes[1].refused, null);
  assert.equal(s.quotes[1].last, 2);
});
