// Black-Scholes with a continuous dividend yield: price, greeks and implied
// volatility of a European option. US equity options are American, so this is
// labelled "model" wherever it is shown. The same model runs in Rust
// (crates/risk/src/options.rs) for the API; both are tested on the same values.

export type OptionKind = "call" | "put";

export type ModelInput = {
  kind: OptionKind;
  spot: number;
  strike: number;
  /** Time to expiry in years (calendar days / 365). */
  years: number;
  /** Annual volatility, 0.2 = 20 %. */
  vol: number;
  /** Continuous risk-free rate, 0.04 = 4 %. */
  rate: number;
  /** Continuous dividend yield. */
  div: number;
};

export type Greeks = {
  delta: number;
  gamma: number;
  /** Per calendar day. */
  theta: number;
  /** Per volatility point (1 %). */
  vega: number;
};

// erfc by the Chebyshev fit of Numerical Recipes (error below 1.2e-7).
function erfc(x: number): number {
  const z = Math.abs(x);
  const t = 1 / (1 + 0.5 * z);
  const r =
    t *
    Math.exp(
      -z * z - 1.26551223 +
        t * (1.00002368 + t * (0.37409196 + t * (0.09678418 + t * (-0.18628806 +
        t * (0.27886807 + t * (-1.13520398 + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277)))))))),
    );
  return x >= 0 ? r : 2 - r;
}

export const normCdf = (x: number): number => 0.5 * erfc(-x / Math.SQRT2);
export const normPdf = (x: number): number => Math.exp(-0.5 * x * x) / Math.sqrt(2 * Math.PI);

const intrinsic = (i: ModelInput): number => Math.max(0, i.kind === "call" ? i.spot - i.strike : i.strike - i.spot);

function d1d2(i: ModelInput): [number, number] {
  const sd = i.vol * Math.sqrt(i.years);
  const d1 = (Math.log(i.spot / i.strike) + (i.rate - i.div + 0.5 * i.vol * i.vol) * i.years) / sd;
  return [d1, d1 - sd];
}

/** The option's model price. At or after expiry, or with no volatility, its intrinsic value. */
export function price(i: ModelInput): number {
  if (i.years <= 0 || i.vol <= 0) return intrinsic(i);
  const [d1, d2] = d1d2(i);
  const fwdS = i.spot * Math.exp(-i.div * i.years);
  const pvK = i.strike * Math.exp(-i.rate * i.years);
  return i.kind === "call" ? fwdS * normCdf(d1) - pvK * normCdf(d2) : pvK * normCdf(-d2) - fwdS * normCdf(-d1);
}

/** Delta, gamma, theta per day and vega per volatility point. At expiry only delta is left. */
export function greeks(i: ModelInput): Greeks {
  if (i.years <= 0 || i.vol <= 0) {
    const itm = i.kind === "call" ? i.spot > i.strike : i.spot < i.strike;
    return { delta: itm ? (i.kind === "call" ? 1 : -1) : 0, gamma: 0, theta: 0, vega: 0 };
  }
  const [d1, d2] = d1d2(i);
  const qd = Math.exp(-i.div * i.years);
  const rd = Math.exp(-i.rate * i.years);
  const sqrtT = Math.sqrt(i.years);
  const pdf = normPdf(d1);
  const gamma = (qd * pdf) / (i.spot * i.vol * sqrtT);
  const vega = (i.spot * qd * pdf * sqrtT) / 100;
  const decay = -(i.spot * qd * pdf * i.vol) / (2 * sqrtT);
  if (i.kind === "call") {
    const theta = decay - i.rate * i.strike * rd * normCdf(d2) + i.div * i.spot * qd * normCdf(d1);
    return { delta: qd * normCdf(d1), gamma, theta: theta / 365, vega };
  }
  const theta = decay + i.rate * i.strike * rd * normCdf(-d2) - i.div * i.spot * qd * normCdf(-d1);
  return { delta: -qd * normCdf(-d1), gamma, theta: theta / 365, vega };
}

const VOL_MIN = 1e-4;
const VOL_MAX = 5;

/**
 * The volatility at which the model gives `target`, or null when no volatility
 * does: a price at or below the discounted intrinsic value, or above the bound.
 */
export function impliedVol(i: Omit<ModelInput, "vol">, target: number): number | null {
  if (!(target > 0) || i.years <= 0 || !(i.spot > 0) || !(i.strike > 0)) return null;
  const at = (vol: number) => price({ ...i, vol });
  let lo = VOL_MIN;
  let hi = VOL_MAX;
  if (target <= at(lo) || target >= at(hi)) return null;
  // Newton from 30 %, falling back to bisection whenever a step leaves the bracket.
  let vol = 0.3;
  for (let n = 0; n < 100; n++) {
    const diff = at(vol) - target;
    if (Math.abs(diff) < 1e-8) return vol;
    if (diff > 0) hi = vol;
    else lo = vol;
    const v = greeks({ ...i, vol }).vega * 100;
    const next = v > 1e-12 ? vol - diff / v : NaN;
    vol = next > lo && next < hi ? next : (lo + hi) / 2;
  }
  return vol;
}

/** Years from `now` to `expiresAt`, never negative. */
export function yearsTo(expiresAt: Date, now: Date): number {
  return Math.max(0, (expiresAt.getTime() - now.getTime()) / (365 * 24 * 3600 * 1000));
}
