import { test } from "node:test";
import assert from "node:assert/strict";
import {
  rollLegs, searchRootEntries, rollBadgeDue, bannerText, defaultSpreadPrice, clampQty, defaultQty,
  venueToday, visibleRollAlerts, rollOffer, daysUntil, spreadTickOf,
  basisVsFrontMonth, frontMonth, openContracts, rootPick, type ListedFuture,
  type FutureRoot, type AlertRow, type RollTargetRow,
} from "./futures.ts";
import { staleFor } from "./api/liveUpdatesCore.ts";

const es: FutureRoot = {
  code: "ES", name: "E-mini S&P 500", venue: "CME", roll_warn_days: 5, spread_tick: 0.05,
  front: { instrument_id: 11, symbol: "ESZ6", expiry_date: "2026-12-18", roll_date: "2026-12-10", contract_size: 50 },
  next: { instrument_id: 12, symbol: "ESH7", expiry_date: "2027-03-19", roll_date: "2027-03-11", contract_size: 50 },
};
const nq: FutureRoot = {
  code: "NQ", name: "E-mini Nasdaq-100", venue: "CME", roll_warn_days: 5, spread_tick: 0.05,
  front: { instrument_id: 21, symbol: "NQZ6", expiry_date: "2026-12-18", roll_date: "2026-12-10", contract_size: 20 },
  next: null,
};

test("rollLegs: long sells near and buys far", () => {
  assert.equal(rollLegs(4, "ESZ6", "ESH7"), "Sell 4 ESZ6 · Buy 4 ESH7");
});
test("rollLegs: short buys near and sells far", () => {
  assert.equal(rollLegs(-2, "ESZ6", "ESH7"), "Buy 2 ESZ6 · Sell 2 ESH7");
});
test("rollLegs uses an explicit qty over the position", () => {
  assert.equal(rollLegs(4, "ESZ6", "ESH7", 1), "Sell 1 ESZ6 · Buy 1 ESH7");
});

test("search 'es' lists the root entry first, then contracts", () => {
  const out = searchRootEntries("es", [es, nq]);
  assert.equal(out.length, 1);
  assert.equal(out[0].label, "ES → ESZ6 (Dec 2026)");
  assert.equal(out[0].instrument_id, 11);
  assert.equal(searchRootEntries("zzz", [es]).length, 0);
  assert.equal(searchRootEntries("", [es]).length, 0);
  assert.equal(searchRootEntries("nq", [es, nq])[0].symbol, "NQZ6");
  assert.equal(searchRootEntries("nasdaq", [es, nq])[0].symbol, "NQZ6");
});
test("a root without a front contract is not offered", () => {
  assert.equal(searchRootEntries("es", [{ ...es, front: null }]).length, 0);
});

test("venueToday is the Chicago date", () => {
  assert.equal(venueToday(new Date("2026-12-10T03:00:00Z")), "2026-12-09");
  assert.equal(venueToday(new Date("2026-12-10T15:00:00Z")), "2026-12-10");
});
test("daysUntil counts calendar days", () => {
  assert.equal(daysUntil("2026-12-07", "2026-12-10"), 3);
  assert.equal(daysUntil("2026-12-10", "2026-12-10"), 0);
  assert.equal(daysUntil("2026-12-12", "2026-12-10"), -2);
});
test("roll badge from roll_date - warn days", () => {
  assert.equal(rollBadgeDue("2026-12-04", "2026-12-10", 5), false);
  assert.equal(rollBadgeDue("2026-12-05", "2026-12-10", 5), true);
  assert.equal(rollBadgeDue("2026-12-11", "2026-12-10", 5), true);
});

test("banner text", () => {
  assert.equal(bannerText({ contract: "ESZ6", days: 3, qty: 4, portfolio: "ACME" }, true),
    "ESZ6 rolls in 3 days — 4 contracts long in ACME");
  assert.equal(bannerText({ contract: "ESZ6", days: 1, qty: 1, portfolio: "ACME" }, false),
    "ESZ6 rolls in 1 day — 1 contract short in ACME");
  assert.equal(bannerText({ contract: "ESZ6", days: 0, qty: 2, portfolio: "ACME" }, true),
    "ESZ6 rolls today — 2 contracts long in ACME");
  assert.equal(bannerText({ contract: "ESZ6", days: -2, qty: 2, portfolio: "ACME" }, true),
    "ESZ6 roll is 2 days overdue — 2 contracts long in ACME");
});

test("default spread price is net debit (buy mids minus sell mids)", () => {
  assert.equal(defaultSpreadPrice(4, 5000, 5010), 10); // long: far - near
  assert.equal(defaultSpreadPrice(-2, 5000, 5010), -10); // short: near - far
  assert.equal(defaultSpreadPrice(4, null, 5010), null);
  assert.equal(defaultSpreadPrice(4, 5000, null), null);
  assert.equal(defaultSpreadPrice(4, 5000, 5000), 0);
});

test("default spread price rounds to the nearest spread tick", () => {
  // a one-tick book on each leg: mids sit on half ticks of the legs' 0.25
  assert.equal(defaultSpreadPrice(4, 5000.125, 5040.375, 0.05), 40.25);
  assert.equal(defaultSpreadPrice(4, 5000.125, 5040.25, 0.05), 40.15); // 40.125 -> nearest 0.05
  assert.equal(defaultSpreadPrice(-2, 5000.125, 5040.375, 0.05), -40.25);
  assert.equal(defaultSpreadPrice(4, 5000.12, 5040.14, 0.05), 40);
  assert.equal(defaultSpreadPrice(4, 5000, 5000.01, 0.05), 0);
  assert.equal(defaultSpreadPrice(4, 5000, 5000.03, 0.25), 0);
  assert.equal(defaultSpreadPrice(4, 5000, 5000.13, 0.25), 0.25);
  // no tick known: unrounded
  assert.equal(defaultSpreadPrice(4, 5000.125, 5040.25, null), 40.125);
  assert.equal(spreadTickOf("ES", [es, nq]), 0.05);
  assert.equal(spreadTickOf("ZZ", [es]), null);
});

test("qty defaults to the full position and clamps to it", () => {
  assert.equal(defaultQty(-4), 4);
  assert.equal(clampQty(10, 4), 4);
  assert.equal(clampQty(2, -4), 2);
  assert.equal(clampQty(0, 4), null);
  assert.equal(clampQty(-1, 4), null);
  assert.equal(clampQty(Number.NaN, 4), null);
  // whole contracts only
  assert.equal(clampQty(1.5, 4), null);
  assert.equal(clampQty(0.5, 4), null);
  assert.equal(clampQty(3, 4), 3);
});

const alert = (over: Partial<AlertRow> = {}): AlertRow => ({
  id: "a1", kind: "ROLL_DUE", portfolio_id: "p1", instrument_id: 11,
  payload: { root: "ES", contract: "ESZ6", next_contract: "ESH7", next_instrument_id: 12, net_qty: 4, roll_date: "2026-12-10", expires_at: "2026-12-18" },
  created_at: "2026-12-05T00:00:00Z", ...over,
});
test("banner hides alerts whose position is now flat or gone", () => {
  const open = new Map([["p1", [{ instrument_id: "11", net_qty: 4 }]]]);
  assert.equal(visibleRollAlerts([alert()], open).length, 1);
  const flat = new Map([["p1", [{ instrument_id: "11", net_qty: 0 }]]]);
  assert.equal(visibleRollAlerts([alert()], flat).length, 0);
  const gone = new Map([["p1", [] as { instrument_id: string; net_qty: number }[]]]);
  assert.equal(visibleRollAlerts([alert()], gone).length, 0);
  // not loaded yet: hidden; failed to load: shown
  assert.equal(visibleRollAlerts([alert()], new Map()).length, 0);
  assert.equal(visibleRollAlerts([alert()], new Map([["p1", null]])).length, 1);
  assert.equal(visibleRollAlerts([alert({ kind: "OTHER" })], open).length, 0);
});

const target = (over: Partial<RollTargetRow> = {}): RollTargetRow => ({
  portfolio_id: "p1", instrument_id: 11, symbol: "ESZ6", root: "ES", net_qty: 4,
  roll_date: "2026-12-10", roll_warn_days: 5, next: { instrument_id: 12, symbol: "ESH7" }, ...over,
});
test("rollOffer from the OMS's roll target, overdue (and alert dismissed) included", () => {
  const pos = { portfolio_id: "p1", instrument_id: "11", net_qty: 4 };
  const o = rollOffer(pos, [target()], "2026-12-06");
  assert.deepEqual([o?.root, o?.nearSymbol, o?.farSymbol, o?.farInstrumentId, o?.due], ["ES", "ESZ6", "ESH7", 12, true]);
  assert.equal(rollOffer(pos, [target()], "2026-11-01")?.due, false);
  // past the roll date, no alert anywhere: still offered, and due
  const late = rollOffer(pos, [target()], "2026-12-12");
  assert.deepEqual([late?.nearSymbol, late?.farInstrumentId, late?.due], ["ESZ6", 12, true]);
  assert.equal(rollOffer({ ...pos, instrument_id: "99" }, [target()], "2026-12-06"), null);
  assert.equal(rollOffer({ ...pos, portfolio_id: "p2" }, [target()], "2026-12-06"), null);
  assert.equal(rollOffer({ ...pos, net_qty: 0 }, [target()], "2026-12-06"), null);
  assert.equal(rollOffer(pos, [], "2026-12-06"), null);
});

test("a positions notice stales positions and roll targets", () => {
  const stale = staleFor({ type: "positions" });
  assert.equal(stale(["/portfolios", "p1", "positions"]), true);
  assert.equal(stale(["/futures/roll-targets", "p1"]), true);
  assert.equal(stale(["/futures/roots"]), false);
});

test("an alerts notice stales the alerts query only", () => {
  const stale = staleFor({ type: "alerts" });
  assert.equal(stale(["/alerts"]), true);
  assert.equal(stale(["/orders"]), false);
});

// --- Futures tab: front month and basis ----------------------------------

const perp: ListedFuture = { instrument_id: 1, symbol: "BTC-PERP", expiry: null, perpetual: true };
const dec: ListedFuture = { instrument_id: 2, symbol: "ESZ6", expiry: "2026-12-18", perpetual: false };
const mar: ListedFuture = { instrument_id: 3, symbol: "ESH7", expiry: "2027-03-19", perpetual: false };
const sep: ListedFuture = { instrument_id: 4, symbol: "ESU6", expiry: "2026-09-18", perpetual: false };

test("frontMonth is the nearest contract not yet expired, never a perpetual", () => {
  assert.equal(frontMonth([perp, sep, dec, mar], "2026-12-03")?.symbol, "ESZ6");
  assert.equal(frontMonth([perp, sep, dec, mar], "2026-12-18")?.symbol, "ESZ6", "it still trades on its expiry day");
  assert.equal(frontMonth([perp, sep, dec, mar], "2026-12-19")?.symbol, "ESH7");
  assert.equal(frontMonth([perp], "2026-12-03"), null);
});

test("openContracts drops the expired ones and keeps perpetuals", () => {
  assert.deepEqual(openContracts([perp, sep, dec, mar], "2026-12-03").map((c) => c.symbol), ["BTC-PERP", "ESZ6", "ESH7"]);
});

test("basisVsFrontMonth: contract price minus the front month's", () => {
  const prices = { 1: 6010.5, 2: 6000.25, 3: 6050.75 };
  const all = [perp, dec, mar];
  assert.equal(basisVsFrontMonth(mar, all, prices, "2026-12-03"), 50.5);
  assert.equal(basisVsFrontMonth(dec, all, prices, "2026-12-03"), 0, "the front month against itself");
  assert.equal(basisVsFrontMonth(perp, all, prices, "2026-12-03"), 10.25);
});

test("basisVsFrontMonth is null without both prices or a front month", () => {
  assert.equal(basisVsFrontMonth(mar, [dec, mar], { 3: 6050 }, "2026-12-03"), null, "front has no price");
  assert.equal(basisVsFrontMonth(mar, [dec, mar], { 2: 6000, 3: null }, "2026-12-03"), null, "contract has no price");
  assert.equal(basisVsFrontMonth(perp, [perp], { 1: 1 }, "2026-12-03"), null, "no dated contract");
});

test("rootPick: a root search hit picks the root's front month", () => {
  const [hit] = searchRootEntries("es", [es]);
  assert.deepEqual(rootPick(hit), { id: "11", symbol: "ESZ6", venue: "CME", name: "E-mini S&P 500" });
});
