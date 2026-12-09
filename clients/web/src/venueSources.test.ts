// Run with `npm test` (node --test; Node strips the types itself).
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  addSource,
  inUse,
  removeSource,
  reorderSource,
  spareGroups,
  changeSummary,
  coverText,
  initialOrder,
  moveProduct,
  headerPriceSource,
  priceDetails,
  priceLabel,
  markPriceFields,
  pricesNow,
  rowWarnings,
  saveBody,
  savedState,
  toggleProduct,
  withDisabled,
  unpricedText,
  dayPnlTotal,
  winner,
} from "./venueSources.ts";
import type { VenueProduct, VenueSources } from "./api/types.ts";

const product = (over: Partial<VenueProduct>): VenueProduct => ({
  code: "IBKR_TWS",
  provider: "Interactive Brokers",
  label: "IBKR (TWS)",
  kind: "broker_relay",
  status: "live",
  covers: 6,
  rank: 1,
  enabled: true,
  available: true,
  note: null,
  contracts: [],
  ...over,
});

const venue = (over: Partial<VenueSources>): VenueSources => ({
  venue: "XCME",
  label: "CME",
  listings: 6,
  listings_held: 2,
  exclusive: false,
  products: [],
  contract_markets: [],
  ...over,
});

const cme = venue({
  products: [
    product({ code: "IBKR_TWS", status: "delayed", rank: 1 }),
    product({ code: "DATABENTO", provider: "Databento", label: "Databento GLBX", kind: "vendor", rank: 2 }),
  ],
});

// --- moveProduct ---------------------------------------------------------

test("moveProduct moves a product one place up or down", () => {
  assert.deepEqual(moveProduct(["A", "B", "C"], "B", -1), ["B", "A", "C"]);
  assert.deepEqual(moveProduct(["A", "B", "C"], "B", 1), ["A", "C", "B"]);
});

test("moveProduct leaves the order alone at either end or for an unknown code", () => {
  assert.deepEqual(moveProduct(["A", "B"], "A", -1), ["A", "B"]);
  assert.deepEqual(moveProduct(["A", "B"], "B", 1), ["A", "B"]);
  assert.deepEqual(moveProduct(["A", "B"], "Z", 1), ["A", "B"]);
});

test("moveProduct does not change the order it was given", () => {
  const order = ["A", "B"];
  moveProduct(order, "B", -1);
  assert.deepEqual(order, ["A", "B"]);
});

// --- order, winner and save body -----------------------------------------

test("initialOrder is by rank, with unranked products last in server order", () => {
  const row = venue({
    products: [
      product({ code: "ALPACA", rank: null, kind: "different_market", status: "different_market", covers: 0 }),
      product({ code: "DATABENTO", rank: 2 }),
      product({ code: "IBKR_TWS", rank: 1 }),
      product({ code: "OKX", rank: null }),
    ],
  });
  assert.deepEqual(initialOrder(row), ["IBKR_TWS", "DATABENTO", "ALPACA", "OKX"]);
});

test("winner is the first enabled live or delayed product that covers something", () => {
  const row = venue({
    products: [
      product({ code: "A", status: "down", rank: 1 }),
      product({ code: "B", enabled: false, rank: 2 }),
      product({ code: "C", covers: 0, rank: 3 }),
      product({ code: "D", status: "delayed", rank: 4 }),
    ],
  });
  assert.equal(winner(row, initialOrder(row))?.code, "D");
  assert.equal(winner(venue({ products: [] }), []), null);
});

test("saveBody sends every product once and the disabled ones as on the row", () => {
  const row = venue({
    products: [
      product({ code: "IBKR_TWS", rank: 1 }),
      product({ code: "DATABENTO", rank: 2, enabled: false }),
      product({ code: "ALPACA", rank: null, kind: "different_market", status: "different_market", covers: 0 }),
    ],
  });
  assert.deepEqual(saveBody(row, ["DATABENTO", "IBKR_TWS", "ALPACA"]), {
    order: ["DATABENTO", "IBKR_TWS", "ALPACA"],
    disabled: ["DATABENTO"],
  });
});

// --- changeSummary -------------------------------------------------------

test("changeSummary names the listings that move to a new source", () => {
  const before = { XCME: ["IBKR_TWS", "DATABENTO"] };
  const after = { XCME: ["DATABENTO", "IBKR_TWS"] };
  assert.deepEqual(changeSummary(before, after, [cme]), ["CME: 6 listings move from IBKR to Databento"]);
});

test("changeSummary says 'up to' when the old winner does not cover the whole row", () => {
  const part = venue({ ...cme, products: [{ ...cme.products[0], covers: 4 }, cme.products[1]] });
  assert.deepEqual(changeSummary({ XCME: ["IBKR_TWS", "DATABENTO"] }, { XCME: ["DATABENTO", "IBKR_TWS"] }, [part]), [
    "CME: up to 4 listings move from IBKR to Databento",
  ]);
});

test("changeSummary: disabling the winner moves its listings to the next source", () => {
  const before = savedState(cme);
  const after = { order: before.order, disabled: ["IBKR_TWS"] };
  assert.deepEqual(changeSummary({ XCME: before }, { XCME: after }, [cme]), ["CME: 6 listings move from IBKR to Databento"]);
});

test("changeSummary: turning a source on or off without moving prices", () => {
  const row = venue({ ...cme, products: [cme.products[0], { ...cme.products[1], enabled: false, rank: null }] });
  const before = savedState(row);
  assert.deepEqual(before, { order: ["IBKR_TWS", "DATABENTO"], disabled: ["DATABENTO"] });
  assert.deepEqual(changeSummary({ XCME: before }, { XCME: { order: before.order, disabled: [] } }, [row]), [
    "CME: Databento turned on, prices stay with IBKR",
  ]);
});

test("changeSummary: turning on the first usable source, or off the only one", () => {
  const off = venue({ ...cme, products: cme.products.map((p) => ({ ...p, enabled: false })) });
  const before = savedState(off);
  assert.deepEqual(changeSummary({ XCME: before }, { XCME: { order: before.order, disabled: ["IBKR_TWS"] } }, [off]), [
    "CME: 6 listings get prices from Databento",
  ]);
  const on = savedState(cme);
  assert.deepEqual(
    changeSummary({ XCME: on }, { XCME: { order: on.order, disabled: ["IBKR_TWS", "DATABENTO"] } }, [cme]),
    ["CME: IBKR, Databento turned off; no source can price it"],
  );
});

test("toggleProduct turns a product on or off without changing its input", () => {
  const disabled = ["DATABENTO"];
  assert.deepEqual(toggleProduct(disabled, "DATABENTO"), []);
  assert.deepEqual(toggleProduct(disabled, "IBKR_TWS"), ["DATABENTO", "IBKR_TWS"]);
  assert.deepEqual(disabled, ["DATABENTO"]);
});

test("withDisabled overrides each product's enabled flag; the warnings follow", () => {
  const row = withDisabled(cme, ["DATABENTO"]);
  assert.deepEqual(row.products.map((p) => p.enabled), [true, false]);
  assert.deepEqual(rowWarnings(withDisabled(cme, ["DATABENTO", "IBKR_TWS"])).map((w) => w.text), ["● no price: set up a source"]);
  assert.equal(cme.products[1].enabled, true);
});

test("saveBody sends the edited disabled set", () => {
  assert.deepEqual(saveBody(withDisabled(cme, ["IBKR_TWS"]), ["DATABENTO", "IBKR_TWS"]), {
    order: ["DATABENTO", "IBKR_TWS"],
    disabled: ["IBKR_TWS"],
  });
});

test("changeSummary says when only the backup order changes", () => {
  const row = venue({
    products: [
      product({ code: "IBKR_TWS", rank: 1 }),
      product({ code: "DATABENTO", provider: "Databento", rank: 2 }),
      product({ code: "ALPACA", provider: "Alpaca", rank: 3, status: "different_market", kind: "different_market", covers: 0 }),
    ],
  });
  assert.deepEqual(
    changeSummary({ XCME: ["IBKR_TWS", "DATABENTO", "ALPACA"] }, { XCME: ["IBKR_TWS", "ALPACA", "DATABENTO"] }, [row]),
    ["CME: backup order changes, prices stay with IBKR"],
  );
});

test("changeSummary is empty when nothing changed, and singular for one listing", () => {
  const before = { XCME: ["IBKR_TWS", "DATABENTO"] };
  assert.deepEqual(changeSummary(before, before, [cme]), []);
  const one = venue({ ...cme, listings: 1, products: cme.products.map((p) => ({ ...p, covers: 1 })) });
  assert.deepEqual(changeSummary(before, { XCME: ["DATABENTO", "IBKR_TWS"] }, [one]), [
    "CME: 1 listing moves from IBKR to Databento",
  ]);
});

// --- rowWarnings ---------------------------------------------------------

const texts = (row: VenueSources) => rowWarnings(row).map((w) => w.text);

test("rowWarnings: a venue priced only by its own feed", () => {
  const binance = venue({
    venue: "BINANCE",
    label: "Binance",
    exclusive: true,
    products: [product({ code: "BINANCE", provider: "Binance", kind: "own_feed" })],
  });
  assert.deepEqual(texts(binance), [], "priced: no note");
});

test("rowWarnings: one usable source is no warning", () => {
  const row = venue({ products: [product({ code: "IBKR_TWS" }), product({ code: "DATABENTO", status: "not_set_up" })] });
  assert.deepEqual(texts(row), []);
});

test("rowWarnings: no usable source means no price", () => {
  assert.deepEqual(texts(venue({ products: [] })), ["● no price: set up a source"]);
  const row = venue({
    products: [
      product({ code: "IBKR_TWS", status: "not_subscribed" }),
      product({ code: "DATABENTO", covers: 0 }),
      product({ code: "ALPACA", enabled: false }),
    ],
  });
  assert.deepEqual(texts(row), ["● no price: set up a source"]);
  const okx = venue({ exclusive: true, products: [product({ code: "OKX", kind: "own_feed", status: "off" })] });
  assert.deepEqual(texts(okx), ["● no price: set up a source"]);
});

test("rowWarnings: two usable sources need no warning", () => {
  assert.deepEqual(texts(cme), []);
});

// --- priceLabel ----------------------------------------------------------

const now = new Date("2026-11-26T15:00:12Z");
const priced = {
  mark: 101.5,
  mark_ts: "2026-11-26T15:00:00Z",
  mark_step: "mid" as const,
  mark_source: "IBKR_TWS",
  mark_delayed: false,
  mark_close_date: null,
  no_price_reason: null,
};

test("priceLabel: a mid names its source and age", () => {
  assert.deepEqual(priceLabel(priced, now), { text: "101.5", sub: "IBKR · 12 s", tone: "muted" });
});

test("priceLabel: a last trade says so", () => {
  const l = priceLabel({ ...priced, mark_step: "last", mark_source: "BINANCE", mark_ts: "2026-11-26T14:55:12Z" }, now);
  assert.equal(l.sub, "Binance · last · 5 min");
});

test("priceLabel: a delayed quote is flagged", () => {
  const l = priceLabel({ ...priced, mark_delayed: true }, now);
  assert.equal(l.sub, "IBKR · delayed · 12 s");
  assert.equal(l.tone, "warn");
});

test("priceLabel: a close shows its session date", () => {
  const l = priceLabel(
    { ...priced, mark_step: "close", mark_ts: "2026-11-21T21:00:00Z", mark_close_date: "2026-11-21" },
    now,
  );
  assert.equal(l.sub, "IBKR · close 2026-11-21");
});

test("priceDetails: the hover names the source and how the price was made", () => {
  const close = priceDetails({ ...priced, mark_step: "close", mark_ts: "2026-11-21T21:00:00Z", mark_close_date: "2026-11-21" });
  assert.deepEqual(close.slice(0, 2), ["Source: IBKR", "Price: Official close of 2026-11-21"]);
  assert.match(close[2], /^Session closed /);
  assert.deepEqual(priceDetails({ ...priced, mark_delayed: true }).slice(0, 3), ["Source: IBKR", "Price: Mid of bid and ask", "Delayed data"]);
  assert.equal(priceDetails({ ...priced, mark_step: "last", mark_at_close: true })[1], "Price: Last price of the session (official close not in yet)");
  assert.deepEqual(priceDetails({ ...priced, mark: null, no_price_reason: "no data source set up" }), ["No price: no data source set up"]);
});

test("priceLabel: the session's last mark after the bell says at close", () => {
  const l = priceLabel({ ...priced, mark_step: "last", mark_at_close: true, mark_ts: "2026-11-26T14:59:58Z" }, now);
  assert.deepEqual(l, { text: "101.5", sub: "IBKR · at close", tone: "muted" });
});

test("priceLabel: no price shows why", () => {
  const l = priceLabel(
    { ...priced, mark: null, mark_ts: null, mark_step: null, mark_source: null, no_price_reason: "no data source set up" },
    now,
  );
  assert.deepEqual(l, { text: "no price", sub: "no data source set up", tone: "sell" });
});

// --- totals footnote -----------------------------------------------------

test("unpricedText counts positions without a price, or is null", () => {
  assert.equal(unpricedText({ positions: 42, unpriced: 3 }), "3 of 42 positions without a price");
  assert.equal(unpricedText({ positions: 1, unpriced: 1 }), "1 of 1 position without a price");
  assert.equal(unpricedText({ positions: 42, unpriced: 0 }), null);
});

test("dayPnlTotal: a dash unless an open position has Day P&L", () => {
  // three rows, one flat: the two open ones have none, so the sum is not 0.00
  assert.equal(dayPnlTotal({ day_pnl: 0, day_pnl_missing: 2, open: 2 }), "—");
  assert.equal(dayPnlTotal({ day_pnl: 0, day_pnl_missing: 0, open: 0 }), "—");
  assert.equal(dayPnlTotal({ day_pnl: 12.345, day_pnl_missing: 1, open: 2 }), "12.35");
});

// --- chip and details text -----------------------------------------------

test("coverText: a share of the venue's listings, or all of them for its own feed", () => {
  assert.equal(coverText(cme, cme.products[0]), "6/6");
  assert.equal(coverText(cme, { ...cme.products[0], covers: 0 }), "covers none");
  const own = venue({ exclusive: true, listings: 264, products: [product({ code: "BINANCE", covers: 264 })] });
  assert.equal(coverText(own, own.products[0]), "264 listings");
});

test("pricesNow: the winner prices its listings, the rest are backups or never", () => {
  const order = initialOrder(cme);
  assert.equal(pricesNow(cme, order, cme.products[0]), "6 listings");
  assert.equal(pricesNow(cme, order, cme.products[1]), "backup");
  const dm = product({ code: "ALPACA", status: "different_market", kind: "different_market", covers: 0 });
  assert.equal(pricesNow(cme, order, dm), "never (different market)");
  assert.equal(pricesNow(cme, order, product({ code: "DATABENTO", status: "not_set_up" })), "no (not set up)");
});

// --- in use and the picker ----------------------------------------------

const xnas = venue({
  venue: "XNAS",
  products: [
    product({ code: "IBKR_TWS", rank: 1 }),
    product({ code: "ALPACA", kind: "different_market", status: "different_market", rank: null, enabled: false, covers: 0 }),
    product({ code: "DATABENTO_EQUS_MINI", kind: "vendor", status: "not_set_up", rank: 2, available: false }),
    product({ code: "ALPACA_SIP", kind: "broker_relay", status: "not_set_up", rank: null, enabled: false }),
  ],
});

test("a listed-only source is never in use, even when stored on", () => {
  const e = savedState(xnas);
  assert.deepEqual(inUse(e), ["IBKR_TWS"]);
  const g = spareGroups(xnas, e);
  assert.deepEqual(g.ready.map((p) => p.code), ["ALPACA_SIP"]);
  assert.deepEqual(g.listed.map((p) => p.code), ["DATABENTO_EQUS_MINI"]);
  assert.deepEqual(g.other.map((p) => p.code), ["ALPACA"]);
});

test("adding puts a source last in use; removing turns it off and returns it to the picker", () => {
  const added = addSource(savedState(xnas), "ALPACA_SIP");
  assert.deepEqual(inUse(added), ["IBKR_TWS", "ALPACA_SIP"]);
  assert.ok(!added.disabled.includes("ALPACA_SIP"));
  assert.deepEqual(added.order.slice(0, 2), ["IBKR_TWS", "ALPACA_SIP"]);
  assert.equal(added.order.length, 4, "every product stays in the order");

  const removed = removeSource(added, "IBKR_TWS");
  assert.deepEqual(inUse(removed), ["ALPACA_SIP"]);
  assert.ok(removed.disabled.includes("IBKR_TWS"));
  assert.deepEqual(spareGroups(xnas, removed).ready.map((p) => p.code), ["IBKR_TWS"]);
});

test("dragging reorders only the sources in use", () => {
  const e = addSource(savedState(xnas), "ALPACA_SIP");
  const r = reorderSource(e, 1, 0);
  assert.deepEqual(inUse(r), ["ALPACA_SIP", "IBKR_TWS"]);
  assert.deepEqual(reorderSource(e, 0, 5), e, "out of range is a no-op");
});

test("a policy-enabled broker relay whose status is different_market stays in use", () => {
  const row = venue({
    products: [
      product({ code: "ALPACA", kind: "broker_relay", status: "different_market", rank: 1, enabled: true, available: true }),
      product({ code: "IBKR_TWS", rank: 2, enabled: false }),
    ],
  });
  const e = savedState(row);
  assert.deepEqual(inUse(e), ["ALPACA"]);
  assert.deepEqual(saveBody(withDisabled(row, e.disabled), e.order).disabled, ["IBKR_TWS"]);
});

test("priceLabel: a live price older than a minute turns amber", () => {
  const old = priceLabel({ ...priced, mark_ts: "2026-11-26T14:58:00Z" }, now);
  assert.equal(old.tone, "warn");
  assert.equal(old.sub, "IBKR · 2 min");
  const close = priceLabel({ ...priced, mark_step: "close", mark_close_date: "2026-11-25", mark_ts: "2026-11-25T21:00:00Z" }, now);
  assert.equal(close.tone, "muted", "a close is old by nature, not stale");
});

test("markPriceFields: a /marks row reads like a position's price", () => {
  const row = {
    instrument_id: 7, bid: 112.37, ask: 112.39, mid: 112.38, prev_close: 110.76, pct_change: 1.47,
    price: 112.38, step: "mid" as const, at_close: false, source: "IBKR_TWS", delayed: false,
    as_of: "2026-11-26T15:00:10Z", close_date: null, no_price_reason: null,
  };
  const f = markPriceFields(row);
  assert.deepEqual(f, {
    mark: 112.38, mark_ts: "2026-11-26T15:00:10Z", mark_step: "mid", mark_source: "IBKR_TWS",
    mark_delayed: false, mark_close_date: null, mark_at_close: false, no_price_reason: null,
  });
  assert.equal(priceLabel(f, now).sub, "IBKR · 2 s");
  assert.equal(markPriceFields(null).mark, null, "no row yet: no price");
});

// --- contract sources ----------------------------------------------------

test("rowWarnings: a derivatives market with no enabled contract source says so", () => {
  const opra = venue({
    venue: "OPRA", label: "OPRA", listings: 0, listings_held: 0,
    contract_markets: [{ kind: "options", label: "US listed options" }],
    products: [product({ code: "IBKR_TWS", covers: 0, contracts: ["options"], enabled: false })],
  });
  assert.deepEqual(texts(opra), ["No contract source for US listed options: set up a source"]);
  const on = { ...opra, products: [product({ code: "IBKR_TWS", covers: 0, contracts: ["options"] })] };
  assert.deepEqual(texts(on), [], "an enabled contract source; no listings yet is no price warning either");
});

test("rowWarnings: a source of another kind does not count", () => {
  const cmeBoth = venue({
    contract_markets: [{ kind: "futures", label: "CME futures" }, { kind: "options", label: "CME options" }],
    products: [product({ code: "IBKR_TWS", contracts: ["futures"] })],
  });
  assert.deepEqual(texts(cmeBoth), ["No contract source for CME options: set up a source"]);
});

// --- headerPriceSource ----------------------------------------------------

const closeMark = { price: 5, step: "close" as const, at_close: false, source: "IBKR_TWS", delayed: false, as_of: "2026-12-04T21:00:00Z", close_date: "2026-12-04", no_price_reason: null };
const midMark = { ...closeMark, step: "mid" as const, source: "BINANCE", close_date: null };
const noStream = { book: null, trades: [], bar: null, status: null };
const liveStream = { ...noStream, book: { delayed: false }, status: { products: [{ label: "IBKR", delayed: false }] } };
const hNow = new Date("2026-12-09T15:00:00Z");

test("live_stream_beats_a_close_mark", () => {
  const h = headerPriceSource(closeMark, liveStream, hNow);
  assert.equal(h.sub, "IBKR · live");
  assert.ok(!h.sub.includes("close"));
  assert.equal(h.tone, "muted");
  assert.ok(h.details.includes("Live stream"));
});

test("delayed_book_says_delayed_and_warns", () => {
  const h = headerPriceSource(closeMark, { ...liveStream, book: { delayed: true } }, hNow);
  assert.equal(h.sub, "IBKR · delayed");
  assert.equal(h.tone, "warn");
});

test("a_live_mark_keeps_its_own_source_name", () => {
  assert.equal(headerPriceSource(midMark, liveStream, hNow).sub, "Binance · live");
});

test("no_stream_keeps_the_close_label_short", () => {
  assert.equal(headerPriceSource(closeMark, noStream, hNow).sub, "IBKR · close 12-04");
  const old = { ...closeMark, close_date: "2025-12-04" };
  assert.equal(headerPriceSource(old, noStream, hNow).sub, "IBKR · close 2025-12-04");
});

test("no_mark_and_a_live_stream_uses_the_first_product", () => {
  const s = { ...noStream, trades: [{}], status: { products: [{ label: "Databento", delayed: true }] } };
  const h = headerPriceSource(null, s, hNow);
  assert.equal(h.sub, "Databento · delayed");
  assert.deepEqual(h.details, ["Live stream"]);
  assert.equal(headerPriceSource(null, { ...noStream, bar: {} }, hNow).sub, "live");
});

test("no_mark_and_no_stream_says_no_price", () => {
  assert.equal(headerPriceSource(null, noStream, hNow).sub, "No price");
});
