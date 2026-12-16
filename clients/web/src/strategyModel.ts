// What-if maths for an option strategy and a chain's volatility smile, on the
// Black-Scholes model in optionModel.ts. One expiry per strategy: a chain's
// strategy legs share it. P&L is per share; the UI multiplies by the contract size.

import { greeks, impliedVol, normCdf, price, yearsTo, type Greeks, type OptionKind } from "./optionModel.ts";

/** Shares per US equity option contract. */
export const CONTRACT_SIZE = 100;

/** What the server computed the chain's greeks with (GET /instruments/{id}/options/model). */
export type ModelInputs = { risk_free_rate: number; dividend_yield: number; expires_at: string };

/** The model's market: underlying price, rate, dividend yield and the expiry instant. */
export type Market = { spot: number; rate: number; div: number; expiresAt: Date };

export const marketOf = (inputs: ModelInputs, spot: number): Market => ({
  spot, rate: inputs.risk_free_rate, div: inputs.dividend_yield, expiresAt: new Date(inputs.expires_at),
});

export type ModelLeg = {
  kind: OptionKind;
  strike: number;
  side: "buy" | "sell";
  /** Contracts (a butterfly's body is 2). */
  quantity: number;
  /** Per share, as paid or received. */
  premium: number;
};

const sign = (l: ModelLeg) => (l.side === "buy" ? 1 : -1) * l.quantity;

/** The volatility each leg's premium implies now, or null where none does. */
export function legIvs(legs: ModelLeg[], m: Market, now: Date): (number | null)[] {
  const years = yearsTo(m.expiresAt, now);
  return legs.map((l) => impliedVol({ kind: l.kind, spot: m.spot, strike: l.strike, years, rate: m.rate, div: m.div }, l.premium));
}

/** A leg without its own IV takes the others' average; with none at all, 30 %. */
export function filledIvs(ivs: (number | null)[]): number[] {
  const known = ivs.filter((v): v is number => v !== null);
  const fallback = known.length ? known.reduce((a, b) => a + b, 0) / known.length : 0.3;
  return ivs.map((v) => v ?? fallback);
}

const MIN_VOL = 0.005;

/** The strategy's P&L per share with the underlying at `spot` on `at`, every IV moved by `ivShift` (0.05 = +5 points). */
export function pnlAt(legs: ModelLeg[], ivs: number[], m: Market, spot: number, at: Date, ivShift = 0): number {
  const years = yearsTo(m.expiresAt, at);
  return legs.reduce((sum, l, i) => {
    const value = price({ kind: l.kind, spot, strike: l.strike, years, vol: Math.max(MIN_VOL, ivs[i] + ivShift), rate: m.rate, div: m.div });
    return sum + sign(l) * (value - l.premium);
  }, 0);
}

/** P&L per share at expiry (intrinsic values only). */
export function pnlAtExpiry(legs: ModelLeg[], spot: number): number {
  return legs.reduce((sum, l) => {
    const intrinsic = l.kind === "call" ? Math.max(spot - l.strike, 0) : Math.max(l.strike - spot, 0);
    return sum + sign(l) * (intrinsic - l.premium);
  }, 0);
}

/** Underlying prices to draw: the strikes and the spot with room either side. */
export function priceRange(legs: ModelLeg[], spot: number): [number, number] {
  const xs = [...legs.map((l) => l.strike), spot];
  const lo = Math.min(...xs);
  const hi = Math.max(...xs);
  const span = Math.max(hi - lo, spot * 0.1);
  return [Math.max(0, lo - span), hi + span];
}

export type CurvePoint = { s: number; expiry: number; at: number };

/** Both curves, per share, over `range` in `steps` steps. */
export function payoffCurve(legs: ModelLeg[], ivs: number[], m: Market, at: Date, ivShift: number, range: [number, number], steps = 120): CurvePoint[] {
  const [lo, hi] = range;
  return Array.from({ length: steps + 1 }, (_, i) => {
    const s = lo + ((hi - lo) * i) / steps;
    return { s, expiry: pnlAtExpiry(legs, s), at: pnlAt(legs, ivs, m, s, at, ivShift) };
  });
}

export type ExpiryStats = {
  maxProfit: number | "unlimited";
  maxLoss: number | "unlimited";
  breakevens: number[];
};

/**
 * Max profit and loss per share at expiry, and the breakevens. Payoff is linear between
 * strikes, so its extremes are at a strike or at 0; past the last strike the call count decides.
 */
export function expiryStats(legs: ModelLeg[]): ExpiryStats {
  const strikes = [...new Set(legs.map((l) => l.strike))].sort((a, b) => a - b);
  const knots = [0, ...strikes];
  const values = knots.map((s) => pnlAtExpiry(legs, s));
  const highSlope = legs.reduce((sum, l) => sum + (l.kind === "call" ? sign(l) : 0), 0);
  const top = Math.max(...values);
  const bottom = Math.min(...values);
  const breakevens: number[] = [];
  const crossing = (a: number, b: number, va: number, vb: number) => {
    if ((va <= 0 && vb > 0) || (va >= 0 && vb < 0)) breakevens.push(a + ((b - a) * -va) / (vb - va));
  };
  for (let i = 1; i < knots.length; i++) crossing(knots[i - 1], knots[i], values[i - 1], values[i]);
  // Beyond the last strike the line goes on with slope highSlope.
  const last = knots[knots.length - 1];
  const vLast = values[values.length - 1];
  if (highSlope !== 0 && Math.sign(vLast) === -Math.sign(highSlope) && vLast !== 0) breakevens.push(last - vLast / highSlope);
  return {
    maxProfit: highSlope > 0 ? "unlimited" : Math.max(top, vLast),
    maxLoss: highSlope < 0 ? "unlimited" : Math.min(bottom, vLast),
    breakevens: breakevens.map((b) => Math.round(b * 100) / 100),
  };
}

/** P(underlying above `k` at expiry), risk-neutral, at volatility `vol`. */
function probAbove(m: Market, k: number, vol: number, years: number): number {
  if (k <= 0) return 1;
  const sd = vol * Math.sqrt(years);
  return normCdf((Math.log(m.spot / k) + (m.rate - m.div - 0.5 * vol * vol) * years) / sd);
}

/**
 * The chance the strategy ends in profit at expiry: the risk-neutral lognormal at
 * volatility `vol` (the at-the-money IV), over the price bands where the expiry payoff is positive.
 */
export function chanceOfProfit(legs: ModelLeg[], m: Market, vol: number, now: Date): number | null {
  const years = yearsTo(m.expiresAt, now);
  if (years <= 0 || !(vol > 0) || legs.length === 0) return null;
  const { breakevens } = expiryStats(legs);
  const cuts = [0, ...breakevens, Infinity];
  let p = 0;
  for (let i = 1; i < cuts.length; i++) {
    const a = cuts[i - 1];
    const b = cuts[i];
    const mid = b === Infinity ? a * 2 + 1 : (a + b) / 2;
    if (pnlAtExpiry(legs, mid) > 0) p += probAbove(m, a, vol, years) - (b === Infinity ? 0 : probAbove(m, b, vol, years));
  }
  return Math.min(1, Math.max(0, p));
}

/** The strategy's greeks per contract set: delta in shares, theta and vega in dollars. */
export function netGreeks(legs: ModelLeg[], ivs: number[], m: Market, now: Date): Greeks {
  const years = yearsTo(m.expiresAt, now);
  const total: Greeks = { delta: 0, gamma: 0, theta: 0, vega: 0 };
  legs.forEach((l, i) => {
    const g = greeks({ kind: l.kind, spot: m.spot, strike: l.strike, years, vol: ivs[i], rate: m.rate, div: m.div });
    const n = sign(l) * CONTRACT_SIZE;
    total.delta += n * g.delta;
    total.gamma += n * g.gamma;
    total.theta += n * g.theta;
    total.vega += n * g.vega;
  });
  return total;
}

// ---------------------------------------------------------------------------
// Smile
// ---------------------------------------------------------------------------

export type Quote = { bid: number | null; ask: number | null; last?: number | null };

export type SmilePoint = {
  strike: number;
  /** The side the IV comes from: the out-of-the-money one, puts below the spot and calls above. */
  kind: OptionKind;
  iv: number;
  bidIv: number | null;
  askIv: number | null;
  /** The price the IV is solved from: the bid–ask mid, else (no two-sided quote, as when the market is closed) the last trade. */
  from: "mid" | "last";
};

/** IV per strike from the out-of-the-money side's mid, else its last trade; strikes with neither are left out. */
export function smile(
  rows: { strike: number; call: Quote | null; put: Quote | null }[],
  m: Market,
  now: Date,
): SmilePoint[] {
  const years = yearsTo(m.expiresAt, now);
  const out: SmilePoint[] = [];
  for (const r of rows) {
    const kind: OptionKind = r.strike < m.spot ? "put" : "call";
    const q = kind === "put" ? r.put : r.call;
    if (!q) continue;
    const at = (p: number) => impliedVol({ kind, spot: m.spot, strike: r.strike, years, rate: m.rate, div: m.div }, p);
    if (q.bid != null && q.ask != null && q.bid > 0 && q.ask >= q.bid) {
      const iv = at((q.bid + q.ask) / 2);
      if (iv !== null) out.push({ strike: r.strike, kind, iv, bidIv: at(q.bid), askIv: at(q.ask), from: "mid" });
    } else if (q.last != null && q.last > 0) {
      const iv = at(q.last);
      if (iv !== null) out.push({ strike: r.strike, kind, iv, bidIv: null, askIv: null, from: "last" });
    }
  }
  return out;
}

/** The IV at the spot, interpolated between the strikes either side. */
export function atmIv(points: SmilePoint[], spot: number): number | null {
  if (points.length === 0) return null;
  const below = [...points].reverse().find((p) => p.strike <= spot);
  const above = points.find((p) => p.strike >= spot);
  if (!below) return above!.iv;
  if (!above) return below.iv;
  if (above.strike === below.strike) return below.iv;
  return below.iv + ((above.iv - below.iv) * (spot - below.strike)) / (above.strike - below.strike);
}

/** One standard deviation of the underlying by expiry: spot × IV × √years. */
export const expectedMove = (spot: number, iv: number, years: number): number => spot * iv * Math.sqrt(years);

export type Skew = { riskReversal: number; butterfly: number; putStrike: number; callStrike: number };

/**
 * 25-delta risk reversal (call IV − put IV) and butterfly ((call IV + put IV) / 2 − ATM IV),
 * interpolating each wing's IV at the strike where its delta crosses ±0.25.
 */
export function skew25(points: SmilePoint[], m: Market, now: Date): Skew | null {
  const years = yearsTo(m.expiresAt, now);
  const atm = atmIv(points, m.spot);
  if (atm === null || years <= 0) return null;
  // Each strike's IV prices its call and its put alike, so either wing reads every strike.
  const delta = (p: SmilePoint, kind: OptionKind) =>
    greeks({ kind, spot: m.spot, strike: p.strike, years, vol: p.iv, rate: m.rate, div: m.div }).delta;
  const at = (kind: OptionKind, target: number): { iv: number; strike: number } | null => {
    const side = points;
    for (let i = 1; i < side.length; i++) {
      const a = delta(side[i - 1], kind);
      const b = delta(side[i], kind);
      if ((a - target) * (b - target) <= 0 && a !== b) {
        const t = (target - a) / (b - a);
        return { iv: side[i - 1].iv + t * (side[i].iv - side[i - 1].iv), strike: side[i - 1].strike + t * (side[i].strike - side[i - 1].strike) };
      }
    }
    return null;
  };
  const put = at("put", -0.25);
  const call = at("call", 0.25);
  if (!put || !call) return null;
  return { riskReversal: call.iv - put.iv, butterfly: (call.iv + put.iv) / 2 - atm, putStrike: put.strike, callStrike: call.strike };
}

// ---------------------------------------------------------------------------
// Presets
// ---------------------------------------------------------------------------

export type PresetName =
  | "long_call" | "long_put" | "bull_call_spread" | "bear_put_spread"
  | "long_straddle" | "long_strangle" | "iron_condor" | "call_butterfly";

export const PRESETS: { name: PresetName; label: string }[] = [
  { name: "long_call", label: "Long call" },
  { name: "long_put", label: "Long put" },
  { name: "bull_call_spread", label: "Bull call spread" },
  { name: "bear_put_spread", label: "Bear put spread" },
  { name: "long_straddle", label: "Long straddle" },
  { name: "long_strangle", label: "Long strangle" },
  { name: "iron_condor", label: "Short iron condor" },
  { name: "call_butterfly", label: "Call butterfly" },
];

/** A preset leg: the strike as an offset in listed strikes from the at-the-money one. */
export type PresetLeg = { kind: OptionKind; offset: number; side: "buy" | "sell"; quantity: number };

const leg = (kind: OptionKind, offset: number, side: "buy" | "sell", quantity = 1): PresetLeg => ({ kind, offset, side, quantity });

/** The legs of a preset, `width` strikes apart (spreads, strangle, wings). */
export function presetLegs(name: PresetName, width: number): PresetLeg[] {
  const w = Math.max(1, Math.round(width));
  switch (name) {
    case "long_call": return [leg("call", 0, "buy")];
    case "long_put": return [leg("put", 0, "buy")];
    case "bull_call_spread": return [leg("call", 0, "buy"), leg("call", w, "sell")];
    case "bear_put_spread": return [leg("put", 0, "buy"), leg("put", -w, "sell")];
    case "long_straddle": return [leg("call", 0, "buy"), leg("put", 0, "buy")];
    case "long_strangle": return [leg("put", -w, "buy"), leg("call", w, "buy")];
    case "iron_condor": return [leg("put", -2 * w, "buy"), leg("put", -w, "sell"), leg("call", w, "sell"), leg("call", 2 * w, "buy")];
    case "call_butterfly": return [leg("call", -w, "buy"), leg("call", 0, "sell", 2), leg("call", w, "buy")];
  }
}
