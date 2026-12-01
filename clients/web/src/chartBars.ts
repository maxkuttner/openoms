// Pure chart logic: bar sizes, folding the live 1m bar into the selected size, paging
// older history, and the order / position lines. No browser or api imports (node tests).

import type { Candle } from "./marketData.ts";

export const FAVOURITE_SIZES = ["1m", "5m", "15m", "1h", "4h", "1D"] as const;
export const MORE_SIZES = ["3m", "30m", "2h", "8h", "12h", "3D", "1W", "1M"] as const;
export type BarSize = (typeof FAVOURITE_SIZES)[number] | (typeof MORE_SIZES)[number];

const FIXED: Record<string, number> = {
  "1m": 60, "3m": 180, "5m": 300, "15m": 900, "30m": 1800,
  "1h": 3600, "2h": 7200, "4h": 14400, "8h": 28800, "12h": 43200,
  "1D": 86400, "3D": 259200, "1W": 604800,
};
const DAY = 86400;

/** Sessions for VWAP: one per UTC day. (The cockpit has no venue calendar, so 24/7 and exchange venues alike reset at 00:00 UTC.) */
export const utcDay = (t: number): number => Math.floor(t / DAY) * DAY;

const isDaily = (size: BarSize) => size === "1D" || size === "3D" || size === "1W" || size === "1M";

/** Open time of the minute/hour-sized bar holding `t` (UTC-aligned). */
export function barBucket(t: number, size: BarSize): number {
  if (size === "1D") return utcDay(t);
  const s = FIXED[size];
  return s ? Math.floor(t / s) * s : t;
}

/** End (exclusive) of a daily-or-larger bar that opens at `start`. */
function dailyEnd(start: number, size: BarSize): number {
  if (size === "1M") {
    const d = new Date(start * 1000);
    return Date.UTC(d.getUTCFullYear(), d.getUTCMonth() + 1, 1) / 1000;
  }
  return start + FIXED[size];
}

/** The 1m bars folded into the candle being drawn: its open time and the minutes by open time. */
export type Live = { bucket: number; minutes: Map<number, Candle> };

/**
 * Fold the live 1m bar `bar` into the selected `size`. `base` is the last history candle.
 * Returns the candle to draw and the new fold state, or null when the bar must be ignored:
 * older than history, or (1D and up) not inside the last history candle.
 * Volume never double counts what history already holds: it is the larger of the two.
 */
export function foldLive(base: Candle | undefined, live: Live, bar: Candle, size: BarSize): { candle: Candle; live: Live } | null {
  let bucket: number;
  if (isDaily(size)) {
    if (!base || bar.time < base.time || bar.time >= dailyEnd(base.time, size)) return null;
    bucket = base.time;
  } else {
    bucket = barBucket(bar.time, size);
    if (base && bucket < base.time) return null;
  }
  const minutes = new Map(live.bucket === bucket ? live.minutes : []);
  minutes.set(bar.time, bar);
  const ms = [...minutes.values()].sort((a, b) => a.time - b.time);
  const from = base && base.time === bucket ? base : undefined;
  const liveVolume = ms.reduce((s, m) => s + m.volume, 0);
  const candle: Candle = {
    time: bucket,
    open: from ? from.open : ms[0].open,
    high: Math.max(from ? from.high : -Infinity, ...ms.map((m) => m.high)),
    low: Math.min(from ? from.low : Infinity, ...ms.map((m) => m.low)),
    close: ms[ms.length - 1].close,
    volume: from ? Math.max(from.volume, liveVolume) : liveVolume,
    origin: ms[ms.length - 1].origin,
    product: ms[ms.length - 1].product,
  };
  if (candle.origin === undefined) delete candle.origin;
  if (candle.product === undefined) delete candle.product;
  return { candle, live: { bucket, minutes } };
}

/** Prepend an older page to the history, oldest first, keeping what is already loaded on overlap. */
export function mergeOlder(current: Candle[], older: Candle[]): { bars: Candle[]; added: number } {
  const have = new Set(current.map((b) => b.time));
  const fresh = older.filter((b) => !have.has(b.time));
  const seen = new Set<number>();
  const uniq = fresh.filter((b) => (seen.has(b.time) ? false : (seen.add(b.time), true)));
  uniq.sort((a, b) => a.time - b.time);
  return { bars: [...uniq, ...current], added: uniq.length };
}

type OrderLike = { instrument_id: string; side: string; status: string; limit_price: number | null; leaves_qty: number };
const DONE = new Set(["filled", "canceled", "rejected", "expired"]);

export type PriceLine = { price: number; title: string };

/** Open limit orders on a listing as `"<BUY|SELL> <qty> @ <price>"` lines (remaining quantity). */
export function orderLines(rows: OrderLike[], instrumentId: number): (PriceLine & { side: string })[] {
  return rows
    .filter((o) => o.instrument_id === String(instrumentId) && !DONE.has(o.status) && o.limit_price !== null && o.leaves_qty > 0)
    .map((o) => ({ price: o.limit_price!, side: o.side.toLowerCase(), title: `${o.side.toUpperCase()} ${o.leaves_qty} @ ${o.limit_price}` }));
}

type PositionLike = { instrument_id: string; net_qty: number; avg_cost: number };

/** Average entry of the listing's position (across the portfolios given) as `"Entry <qty>"`; null when flat. */
export function positionLine(rows: PositionLike[], instrumentId: number): PriceLine | null {
  const mine = rows.filter((p) => p.instrument_id === String(instrumentId) && p.net_qty !== 0);
  const net = mine.reduce((s, p) => s + p.net_qty, 0);
  const gross = mine.reduce((s, p) => s + Math.abs(p.net_qty), 0);
  if (mine.length === 0 || net === 0) return null;
  return { price: mine.reduce((s, p) => s + Math.abs(p.net_qty) * p.avg_cost, 0) / gross, title: `Entry ${net}` };
}
