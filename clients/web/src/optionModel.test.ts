import { test } from "node:test";
import assert from "node:assert/strict";
import { greeks, impliedVol, normCdf, price, yearsTo, type ModelInput } from "./optionModel.ts";

const near = (actual: number, expected: number, tol: number) =>
  assert.ok(Math.abs(actual - expected) <= tol, `${actual} is not within ${tol} of ${expected}`);

// Haug, "The Complete Guide to Option Pricing Formulas": S = K = 100, T = 1, r = 5 %, σ = 20 %.
const ATM: ModelInput = { kind: "call", spot: 100, strike: 100, years: 1, vol: 0.2, rate: 0.05, div: 0 };

test("the normal distribution is accurate to the fourth decimal", () => {
  near(normCdf(0), 0.5, 1e-7);
  near(normCdf(0.35), 0.636831, 1e-6);
  near(normCdf(-1.96), 0.024998, 1e-6);
});

test("prices match the textbook", () => {
  near(price(ATM), 10.4506, 1e-4);
  near(price({ ...ATM, kind: "put" }), 5.5735, 1e-4);
  // Hull, Example 15.6: S = 42, K = 40, r = 10 %, σ = 20 %, T = 0.5.
  const hull = { kind: "call" as const, spot: 42, strike: 40, years: 0.5, vol: 0.2, rate: 0.1, div: 0 };
  near(price(hull), 4.76, 0.005);
  near(price({ ...hull, kind: "put" }), 0.81, 0.005);
  // Hull, Example 17.1 (index with a dividend yield): S = 930, K = 900, r = 8 %, q = 3 %, σ = 20 %, T = 2 months.
  near(price({ kind: "call", spot: 930, strike: 900, years: 2 / 12, vol: 0.2, rate: 0.08, div: 0.03 }), 51.83, 0.01);
});

test("greeks match the textbook, theta per day and vega per point", () => {
  const call = greeks(ATM);
  near(call.delta, 0.636831, 1e-5);
  near(call.gamma, 0.018762, 1e-5);
  near(call.vega, 0.375240, 1e-5);
  near(call.theta, -6.414 / 365, 1e-5);
  const put = greeks({ ...ATM, kind: "put" });
  near(put.delta, 0.636831 - 1, 1e-5);
  near(put.gamma, call.gamma, 1e-12);
  near(put.theta, -1.658 / 365, 1e-5);
});

test("calls and puts keep put-call parity, with a dividend yield", () => {
  for (const strike of [80, 100, 125]) {
    const i = { ...ATM, strike, div: 0.02 };
    const parity = i.spot * Math.exp(-i.div * i.years) - strike * Math.exp(-i.rate * i.years);
    near(price(i) - price({ ...i, kind: "put" }), parity, 1e-6);
  }
});

test("implied volatility gives back the volatility that made the price", () => {
  for (const vol of [0.05, 0.2, 0.75, 2]) {
    for (const kind of ["call", "put"] as const) {
      const i = { ...ATM, kind, strike: 110, vol };
      near(impliedVol(i, price(i))!, vol, 1e-6);
    }
  }
});

test("no implied volatility for an impossible price", () => {
  assert.equal(impliedVol(ATM, 0), null);
  // Below the discounted intrinsic value of a deep call.
  assert.equal(impliedVol({ ...ATM, strike: 50 }, 40), null);
  assert.equal(impliedVol({ ...ATM, years: 0 }, 5), null);
});

test("at expiry an option is worth its intrinsic value", () => {
  assert.equal(price({ ...ATM, spot: 110, years: 0 }), 10);
  assert.deepEqual(greeks({ ...ATM, spot: 90, years: 0, kind: "put" }), { delta: -1, gamma: 0, theta: 0, vega: 0 });
  assert.equal(yearsTo(new Date("2026-01-01"), new Date("2026-02-01")), 0);
});
