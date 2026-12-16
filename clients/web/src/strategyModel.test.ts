import { test } from "node:test";
import assert from "node:assert/strict";
import { price } from "./optionModel.ts";
import {
  atmIv, chanceOfProfit, expectedMove, expiryStats, filledIvs, legIvs, netGreeks, payoffCurve, pnlAt, pnlAtExpiry,
  presetLegs, priceRange, skew25, smile, type Market, type ModelLeg,
} from "./strategyModel.ts";

const near = (actual: number, expected: number, tol: number) =>
  assert.ok(Math.abs(actual - expected) <= tol, `${actual} is not within ${tol} of ${expected}`);

const NOW = new Date("2026-01-02T15:00:00Z");
const YEAR = new Date(NOW.getTime() + 365 * 86_400_000);
const M: Market = { spot: 100, rate: 0.05, div: 0, expiresAt: YEAR };
const prem = (kind: "call" | "put", strike: number, vol = 0.2) => price({ kind, spot: 100, strike, years: 1, vol, rate: 0.05, div: 0 });

const spread: ModelLeg[] = [
  { kind: "call", strike: 100, side: "buy", quantity: 1, premium: 10.45 },
  { kind: "call", strike: 110, side: "sell", quantity: 1, premium: 6.04 },
];

test("a bull call spread risks its debit and makes the width less the debit", () => {
  const s = expiryStats(spread);
  near(s.maxLoss as number, -4.41, 1e-9);
  near(s.maxProfit as number, 5.59, 1e-9);
  assert.deepEqual(s.breakevens, [104.41]);
});

test("open-ended payoffs are unlimited on the open side", () => {
  const call: ModelLeg[] = [{ kind: "call", strike: 100, side: "buy", quantity: 1, premium: 5 }];
  assert.equal(expiryStats(call).maxProfit, "unlimited");
  assert.equal(expiryStats(call).maxLoss, -5);
  const short: ModelLeg[] = [{ ...call[0], side: "sell" }];
  assert.equal(expiryStats(short).maxLoss, "unlimited");
  assert.deepEqual(expiryStats(short).breakevens, [105]);
  // A long put's best case is the underlying at 0.
  const put: ModelLeg[] = [{ kind: "put", strike: 100, side: "buy", quantity: 1, premium: 5 }];
  assert.equal(expiryStats(put).maxProfit, 95);
});

test("a butterfly's body counts twice", () => {
  const fly = presetLegs("call_butterfly", 1).map((p, i) => ({ kind: p.kind, strike: 100 + p.offset * 5, side: p.side, quantity: p.quantity, premium: [7, 4, 2][i] }));
  // debit 7 - 2*4 + 2 = 1; max at the body: 5 - 1.
  near(pnlAtExpiry(fly, 100), 4, 1e-9);
  near(pnlAtExpiry(fly, 120), -1, 1e-9);
  assert.deepEqual(expiryStats(fly).breakevens, [96, 104]);
});

test("premiums priced at 20 % imply 20 %, and P&L today is zero at the spot", () => {
  const legs: ModelLeg[] = [
    { kind: "call", strike: 100, side: "buy", quantity: 1, premium: prem("call", 100) },
    { kind: "put", strike: 90, side: "sell", quantity: 1, premium: prem("put", 90) },
  ];
  const ivs = filledIvs(legIvs(legs, M, NOW));
  ivs.forEach((v) => near(v, 0.2, 1e-6));
  near(pnlAt(legs, ivs, M, 100, NOW), 0, 1e-6);
  // At expiry the model curve meets the expiry payoff.
  near(pnlAt(legs, ivs, M, 120, YEAR), pnlAtExpiry(legs, 120), 1e-9);
  // Raising IV helps a net long-vega position.
  assert.ok(pnlAt(legs, ivs, M, 100, NOW, 0.05) > 0);
  const curve = payoffCurve(legs, ivs, M, NOW, 0, priceRange(legs, 100), 10);
  assert.equal(curve.length, 11);
});

test("a leg with no implied volatility takes the others' average", () => {
  assert.deepEqual(filledIvs([0.2, null, 0.4]), [0.2, 0.30000000000000004, 0.4]);
  assert.deepEqual(filledIvs([null]), [0.3]);
});

test("chance of profit of a long call is the chance of ending above its breakeven", () => {
  const call: ModelLeg[] = [{ kind: "call", strike: 100, side: "buy", quantity: 1, premium: 10 }];
  // P(S_T > 110) at 20 %: N(d2) with d2 = (ln(100/110) + (0.05 - 0.02)) / 0.2.
  near(chanceOfProfit(call, M, 0.2, NOW)!, 0.37200, 1e-4);
  // A spread and its mirror image together cover every outcome but the breakeven.
  const short = spread.map((l) => ({ ...l, side: l.side === "buy" ? "sell" as const : "buy" as const }));
  near(chanceOfProfit(spread, M, 0.2, NOW)! + chanceOfProfit(short, M, 0.2, NOW)!, 1, 1e-9);
  assert.equal(chanceOfProfit(call, { ...M, expiresAt: NOW }, 0.2, NOW), null);
});

test("net greeks are per 100 shares and cancel in a box", () => {
  const straddle: ModelLeg[] = [
    { kind: "call", strike: 100, side: "buy", quantity: 1, premium: prem("call", 100) },
    { kind: "put", strike: 100, side: "buy", quantity: 1, premium: prem("put", 100) },
  ];
  const g = netGreeks(straddle, [0.2, 0.2], M, NOW);
  near(g.delta, 100 * (0.636831 + 0.636831 - 1), 1e-3);
  near(g.vega, 2 * 37.524, 1e-2);
  assert.ok(g.theta < 0 && g.gamma > 0);
});

test("a flat smile reads back flat, with no skew and the textbook expected move", () => {
  const rows = [80, 90, 95, 100, 105, 110, 120, 130].map((k) => {
    const q = (kind: "call" | "put") => { const p = prem(kind, k, 0.25); return { bid: p - 0.01, ask: p + 0.01 }; };
    return { strike: k, call: q("call"), put: q("put") };
  });
  const pts = smile(rows, M, NOW);
  assert.equal(pts.length, 8);
  assert.equal(pts[0].kind, "put");
  assert.equal(pts[7].kind, "call");
  pts.forEach((p) => { near(p.iv, 0.25, 1e-6); assert.ok(p.bidIv! < p.iv && p.askIv! > p.iv); });
  near(atmIv(pts, 100)!, 0.25, 1e-6);
  near(expectedMove(100, 0.25, 1), 25, 1e-9);
  const skew = skew25(pts, M, NOW)!;
  near(skew.riskReversal, 0, 1e-6);
  near(skew.butterfly, 0, 1e-6);
});

test("a strike without a bid/ask falls back to its last trade, marked as such", () => {
  const rows = [90, 95, 105, 110].map((k) => {
    const kind = k < 100 ? "put" : "call";
    const p = prem(kind, k, 0.3);
    // a closed market: no bid/ask, only a last on 90 and 110; 95 has a two-sided mark
    const q = k === 95 ? { bid: p - 0.01, ask: p + 0.01 } : k === 105 ? { bid: null, ask: null, last: null } : { bid: null, ask: null, last: p };
    return { strike: k, call: kind === "call" ? q : null, put: kind === "put" ? q : null };
  });
  const pts = smile(rows, M, NOW);
  assert.deepEqual(pts.map((p) => [p.strike, p.from]), [[90, "last"], [95, "mid"], [110, "last"]]);
  pts.forEach((p) => near(p.iv, 0.3, 1e-6));
  const last = pts.find((p) => p.from === "last")!;
  assert.equal(last.bidIv, null);
  assert.equal(last.askIv, null);
});

test("a put skew gives a negative risk reversal", () => {
  const vol = (k: number) => 0.25 + (100 - k) * 0.004;
  const rows = [70, 80, 90, 100, 110, 120, 130, 140].map((k) => ({
    strike: k,
    call: { bid: prem("call", k, vol(k)), ask: prem("call", k, vol(k)) },
    put: { bid: prem("put", k, vol(k)), ask: prem("put", k, vol(k)) },
  }));
  const skew = skew25(smile(rows, M, NOW), M, NOW)!;
  assert.ok(skew.riskReversal < -0.05, `${skew.riskReversal}`);
  assert.ok(skew.putStrike < 100 && skew.callStrike > 100);
});

test("presets are built from the at-the-money strike outwards", () => {
  assert.deepEqual(presetLegs("iron_condor", 2).map((l) => [l.kind, l.offset, l.side]), [
    ["put", -4, "buy"], ["put", -2, "sell"], ["call", 2, "sell"], ["call", 4, "buy"],
  ]);
  assert.deepEqual(presetLegs("long_straddle", 3).map((l) => l.offset), [0, 0]);
});
