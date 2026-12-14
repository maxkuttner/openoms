import { test } from "node:test";
import assert from "node:assert/strict";
import { ADVANCED_OPEN_BY_DEFAULT } from "./components/trading/advancedDefaults.ts";
import { effectiveTif, advancedProblem, contingencyFor, orderFields, placementFor, submitBody } from "./components/trading/advanced.ts";
import { EMPTY_ADVANCED, type AdvancedState, type VenueOption } from "./components/trading/types.ts";

const venue = (native: string[]): VenueOption => ({
  broker_code: "X", environment: null, broker_connection_code: null, account_id: "a1",
  eligible: true, reason: null, native_order_types: native, native_contingencies: [], order_flags: [],
});
const adv = (p: Partial<AdvancedState>): AdvancedState => ({ ...EMPTY_ADVANCED, ...p });
const base = {
  orderId: "o1", clientOrderId: "o1", portfolioId: "p1", instrumentId: "7", side: "buy" as const,
  quantity: 2, timeInForce: "gtc" as const,
};
const entry = { otherOrderId: "o2", portfolio_id: "p1", instrument_id: "7", side: "buy" as const, quantity: 2, time_in_force: "gtc" as const };

test("is closed by default", () => {
  assert.equal(ADVANCED_OPEN_BY_DEFAULT, false);
});

test("shows native for a venue that lists stop", () => {
  assert.equal(placementFor(venue(["market", "limit", "stop"]), "stop"), "native");
  assert.equal(placementFor(venue([]), "limit"), "native");
});

test("shows synthetic for stop on a venue without it", () => {
  assert.equal(placementFor(venue(["market", "limit"]), "stop"), "synthetic");
  assert.equal(placementFor(venue(["stop"]), "trailing_stop"), "synthetic");
});

test("refuses stop_limit where nothing can take it and disables send", () => {
  assert.equal(placementFor(venue(["market", "limit", "stop"]), "stop_limit"), "refused");
  assert.equal(placementFor(venue(["stop_limit"]), "stop_limit"), "native");
});

test("stop and stop_limit need their prices", () => {
  assert.ok(advancedProblem("stop", adv({}), ""));
  assert.equal(advancedProblem("stop", adv({ stopPrice: "9" }), ""), null);
  assert.ok(advancedProblem("stop_limit", adv({ stopPrice: "9" }), ""));
  assert.equal(advancedProblem("stop_limit", adv({ stopPrice: "9" }), 8.5), null);
  const f = orderFields("stop_limit", 8.5, adv({ stopPrice: "9" }));
  assert.deepEqual(f, { orderType: "stop_limit", limitPrice: 8.5, stopPrice: 9 });
  assert.deepEqual(orderFields("stop", 8.5, adv({ stopPrice: "9" })), { orderType: "stop", stopPrice: 9 });
});

test("take profit and stop loss together send a bracket body", () => {
  const a = adv({ takeProfit: "110", stopLoss: "95" });
  assert.equal(advancedProblem("market", a, ""), null);
  assert.ok(advancedProblem("market", adv({ takeProfit: "110" }), ""));
  const body = submitBody({ ...base, ...orderFields("market", "", a), contingency: contingencyFor(a, entry) });
  assert.deepEqual(body.contingency, { kind: "bracket", take_profit: 110, stop_loss: 95 });
  assert.equal(body.order_type, "market");
  assert.equal(body.stop_price, undefined);
});

test("oco switch needs a second leg", () => {
  assert.ok(advancedProblem("limit", adv({ oco: true }), 10));
  const a = adv({ oco: true, ocoType: "stop", ocoPrice: "90" });
  assert.equal(advancedProblem("limit", a, 10), null);
  assert.ok(advancedProblem("limit", adv({ oco: true, ocoPrice: "90", takeProfit: "1", stopLoss: "2" }), 10));
  const c = contingencyFor(a, entry);
  assert.equal(c?.kind, "oco");
  if (c?.kind === "oco") {
    assert.equal(c.other.order_id, "o2");
    assert.equal(c.other.order_type, "stop");
    assert.equal(c.other.stop_price, 90);
    assert.equal(c.other.limit_price, undefined);
    assert.equal(c.other.side, "buy");
  }
});

test("trailing sends exactly one of amount or percent", () => {
  const amt = submitBody({ ...base, ...orderFields("trailing_stop", "", adv({ trailValue: "1.5" })) });
  assert.equal(amt.trail_amount, 1.5);
  assert.equal(amt.trail_percent, undefined);
  const pct = submitBody({ ...base, ...orderFields("trailing_stop", "", adv({ trailMode: "percent", trailValue: "2" })) });
  assert.equal(pct.trail_percent, 2);
  assert.equal(pct.trail_amount, undefined);
  assert.ok(advancedProblem("trailing_stop", adv({ trailMode: "percent", trailValue: "100" }), ""));
  assert.ok(advancedProblem("trailing_stop", adv({}), ""));
});

test("a plain limit order sends no advanced fields", () => {
  const body = submitBody({ ...base, ...orderFields("limit", 10, EMPTY_ADVANCED), contingency: contingencyFor(EMPTY_ADVANCED, entry) });
  assert.equal(body.limit_price, 10);
  for (const k of ["stop_price", "trail_amount", "trail_percent", "contingency"] as const) assert.equal(body[k], undefined);
});

const buy = { side: "buy" as const, hasAccount: true };
const sell = { side: "sell" as const, hasAccount: true };

test("a stop, stop-limit or trailing order needs an account", () => {
  const no = { side: "buy" as const, hasAccount: false };
  assert.ok(advancedProblem("stop", adv({ stopPrice: "9" }), "", no));
  assert.ok(advancedProblem("trailing_stop", adv({ trailValue: "1" }), "", no));
  assert.equal(advancedProblem("limit", adv({}), 10, no), null);
});

test("a trailing stop cannot be a bracket entry", () => {
  const a = adv({ trailValue: "1", takeProfit: "110", stopLoss: "95" });
  assert.match(advancedProblem("trailing_stop", a, "", buy) ?? "", /trailing/);
});

test("bracket prices must sit on the right sides of the entry", () => {
  assert.equal(advancedProblem("limit", adv({ takeProfit: "110", stopLoss: "95" }), 100, buy), null);
  assert.ok(advancedProblem("limit", adv({ takeProfit: "95", stopLoss: "110" }), 100, buy));
  assert.equal(advancedProblem("limit", adv({ takeProfit: "95", stopLoss: "110" }), 100, sell), null);
  assert.ok(advancedProblem("limit", adv({ takeProfit: "110", stopLoss: "95" }), 100, sell));
  assert.ok(advancedProblem("stop", adv({ stopPrice: "100", takeProfit: "90", stopLoss: "80" }), "", buy));
  // A market entry has no price to compare.
  assert.equal(advancedProblem("market", adv({ takeProfit: "95", stopLoss: "110" }), "", buy), null);
});

test("stop orders take day or gtc only; held stops are gtc", () => {
  assert.equal(effectiveTif("stop", "ioc", false), "day");
  assert.equal(effectiveTif("stop_limit", "fok", false), "day");
  assert.equal(effectiveTif("stop", "day", true), "gtc");
  assert.equal(effectiveTif("limit", "ioc", false), "ioc");
});
