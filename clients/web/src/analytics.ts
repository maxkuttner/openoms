// Pure logic for the Trade screen's analytics panel: which context it shows,
// key figures from daily bars, and the funding summary of a perpetual.

import type { Candle } from "./marketData";

/** What the panel follows: the options chain, a perpetual, or any other listing. */
export type AnalyticsContext = "options" | "strategy" | "perpetual" | "figures";

/** The tabs each context offers, the first being the default. */
export const CONTEXT_TABS: Record<AnalyticsContext, readonly string[]> = {
  options: ["smile", "term", "surface", "greeks"],
  strategy: ["payoff"],
  perpetual: ["funding", "figures"],
  figures: ["figures"],
};

export const TAB_LABELS: Record<string, string> = {
  smile: "Smile", term: "Term", surface: "Surface", greeks: "Greeks", payoff: "Payoff", funding: "Funding", figures: "Key figures",
};

/** The context for what the screen shows: an open strategy ticket first, then the Options tab, then the listing's class. */
export function analyticsContext(o: { strategyOpen: boolean; optionsTab: boolean; instrumentClass: string | null }): AnalyticsContext {
  if (o.strategyOpen) return "strategy";
  if (o.optionsTab) return "options";
  return o.instrumentClass === "PERPETUAL" ? "perpetual" : "figures";
}

/** The remembered tab when the context still offers it, else the context's first. */
export function shownTab(context: AnalyticsContext, remembered: string | null): string {
  const tabs = CONTEXT_TABS[context];
  return remembered !== null && tabs.includes(remembered) ? remembered : tabs[0];
}

/** Trading days a year used to annualise volatility: crypto trades every day. */
export const periodsPerYear = (assetClass: string | null) => (assetClass === "CRYPTO" ? 365 : 252);

/** Annualised volatility of daily log returns (sample standard deviation); null with fewer than 2 returns. */
export function realisedVol(closes: number[], perYear: number): number | null {
  const r: number[] = [];
  for (let i = 1; i < closes.length; i++) {
    if (closes[i] > 0 && closes[i - 1] > 0) r.push(Math.log(closes[i] / closes[i - 1]));
  }
  if (r.length < 2) return null;
  const mean = r.reduce((a, b) => a + b, 0) / r.length;
  const variance = r.reduce((a, b) => a + (b - mean) ** 2, 0) / (r.length - 1);
  return Math.sqrt(variance) * Math.sqrt(perYear);
}

export type KeyFigures = {
  /** The latest daily bar's session (its open time) and its range and volume. */
  day: { time: number; high: number; low: number; volume: number } | null;
  /** Annualised volatility over the last 30 daily returns. */
  vol30: number | null;
  /** High and low over the loaded daily bars (up to a year). */
  range: { high: number; low: number; days: number } | null;
};

/** Key figures from daily bars, oldest first. */
export function keyFigures(bars: Candle[], perYear: number): KeyFigures {
  if (bars.length === 0) return { day: null, vol30: null, range: null };
  const last = bars[bars.length - 1];
  const closes = bars.slice(-31).map((b) => b.close);
  return {
    day: { time: last.time, high: last.high, low: last.low, volume: last.volume },
    vol30: realisedVol(closes, perYear),
    range: { high: Math.max(...bars.map((b) => b.high)), low: Math.min(...bars.map((b) => b.low)), days: bars.length },
  };
}

export type FundingPoint = { paid_at: string; rate: number };

/** The newest rate and the mean of those shown; null when there are none. */
export function fundingSummary(points: FundingPoint[]): { latest: FundingPoint; mean: number } | null {
  if (points.length === 0) return null;
  return { latest: points[0], mean: points.reduce((a, p) => a + p.rate, 0) / points.length };
}

/** A rate as a percentage with 4 decimals: 0.0001 → "0.0100%". */
export const ratePct = (r: number) => `${(r * 100).toFixed(4)}%`;

type Working = { instrument_id: string | number; status: string };

/** How many of the orders are still working on this listing. */
export function workingCount(orders: Working[], instrumentId: number, terminal: ReadonlySet<string>): number {
  return orders.filter((o) => String(o.instrument_id) === String(instrumentId) && !terminal.has(o.status)).length;
}
