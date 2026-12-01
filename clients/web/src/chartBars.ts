// Pure chart logic: bar sizes, folding the live 1m bar into the selected size, paging
// older history, and the order / position lines. No browser or api imports (node tests).

import type { Candle } from "./marketData.ts";
import type { Session } from "./marketStream.ts";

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

const parts = new Map<string, Intl.DateTimeFormat>();

/**
 * Which VWAP session a time belongs to: the venue's, from its open (in its own time zone,
 * so a session crossing midnight, like CME's 17:00 open, does not reset at 00:00); with no
 * session (24/7 or no calendar) the UTC day. The key is the local date the session opened.
 */
export function sessionKey(session: Session | null): (t: number) => number {
  if (!session) return utcDay;
  const [oh, om] = session.open.split(":").map(Number);
  const openMin = oh * 60 + om;
  let fmt = parts.get(session.tz);
  if (!fmt) {
    fmt = new Intl.DateTimeFormat("en-US", { timeZone: session.tz, hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric", hour: "numeric", minute: "numeric" });
    parts.set(session.tz, fmt);
  }
  return (t) => {
    const p = Object.fromEntries(fmt.formatToParts(new Date(t * 1000)).map((x) => [x.type, Number(x.value)]));
    const day = Date.UTC(p.year, p.month - 1, p.day) / 1000;
    return p.hour * 60 + p.minute >= openMin ? day : day - DAY;
  };
}

const isDaily = (size: BarSize) => size === "1D" || size === "3D" || size === "1W" || size === "1M";

/** Open time of the minute/hour-sized bar holding `t` (UTC-aligned). */
export function barBucket(t: number, size: BarSize): number {
  if (size === "1D") return utcDay(t);
  const s = FIXED[size];
  return s ? Math.floor(t / s) * s : t;
}

/**
 * The session date (as 00:00 UTC seconds, like the server's daily bars) that `t` trades in:
 * the UTC day without a session (24/7 venues); else the venue's local date, moved to the next
 * day after the open when the session crosses midnight (a CME evening open trades for tomorrow).
 */
export function sessionDate(session: Session | null): (t: number) => number {
  if (!session) return utcDay;
  const [oh, om] = session.open.split(":").map(Number);
  const [ch, cm] = session.close.split(":").map(Number);
  const openMin = oh * 60 + om;
  const crosses = ch * 60 + cm <= openMin;
  const local = sessionKey({ ...session, open: "00:00" }); // the local calendar date
  return (t) => {
    const day = local(t);
    if (!crosses) return day;
    const p = new Intl.DateTimeFormat("en-US", { timeZone: session.tz, hourCycle: "h23", hour: "numeric", minute: "numeric" })
      .formatToParts(new Date(t * 1000));
    const n = (k: string) => Number(p.find((x) => x.type === k)?.value ?? 0);
    return n("hour") * 60 + n("minute") >= openMin ? day + DAY : day;
  };
}

/** Open time of the daily-or-larger candle holding session date `day`: 3D from the epoch, 1W from Monday, 1M from the 1st. */
export function dailyBucket(day: number, size: BarSize): number {
  const days = Math.floor(day / DAY);
  if (size === "3D") return Math.floor(days / 3) * 3 * DAY;
  if (size === "1W") return (days - ((days + 3) % 7)) * DAY; // 1970-01-01 was a Thursday
  if (size === "1M") {
    const d = new Date(day * 1000);
    return Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), 1) / 1000;
  }
  return days * DAY;
}

/** The 1m bars folded into the candle being drawn: its open time and the minutes by open time. */
export type Live = { bucket: number; minutes: Map<number, Candle> };

/**
 * Fold the live 1m bar `bar` into the selected `size`. `base` is the last history candle;
 * `day` gives a time's session date (see `sessionDate`) for 1D and up.
 * Returns the candle to draw, the new fold state and whether it `opened` a candle newer than
 * `base`, or null when the bar must be ignored: older than history, or (1D and up) no history.
 * Volume never double counts what history already holds: it is the larger of the two.
 */
export function foldLive(
  base: Candle | undefined, live: Live, bar: Candle, size: BarSize, day: (t: number) => number = utcDay,
): { candle: Candle; live: Live; opened: boolean } | null {
  let bucket: number;
  if (isDaily(size)) {
    if (!base) return null;
    bucket = dailyBucket(day(bar.time), size);
  } else {
    bucket = barBucket(bar.time, size);
  }
  if (base && bucket < base.time) return null;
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
  return { candle, live: { bucket, minutes }, opened: !!base && bucket > base.time };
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

/**
 * Refreshed history over what is loaded: older bars already paged in are kept, the refreshed
 * range replaced, and live candles newer than the refresh (the open period) kept after it.
 */
export function mergeNewest(current: Candle[], fresh: Candle[]): Candle[] {
  if (fresh.length === 0) return current;
  const last = fresh[fresh.length - 1].time;
  return [...current.filter((b) => b.time < fresh[0].time), ...fresh, ...current.filter((b) => b.time > last)];
}

/** Whether a stream frame calls for reloading history: a reconnect after the first open (minutes were missed). */
export const reloadOnReconnect = (reconnects: number): boolean => reconnects > 1;

type OrderLike = { instrument_id: string; side: string; status: string; limit_price: number | null; leaves_qty: number };
const DONE = new Set(["filled", "canceled", "rejected", "expired"]);

export type PriceLine = { price: number; title: string };

/** Open limit orders on a listing as `"<BUY|SELL> <qty> @ <price>"` lines (remaining quantity). */
export function orderLines(rows: OrderLike[], instrumentId: number): (PriceLine & { side: string })[] {
  return rows
    .filter((o) => o.instrument_id === String(instrumentId) && !DONE.has(o.status) && o.limit_price !== null && o.leaves_qty > 0)
    .map((o) => ({ price: o.limit_price!, side: o.side.toLowerCase(), title: `${o.side.toUpperCase()} ${o.leaves_qty} @ ${o.limit_price}` }));
}

type PositionLike = { portfolio_id: string; instrument_id: string; net_qty: number; avg_cost: number };

/**
 * The listing's average-entry lines as `"Entry <qty>"`. Portfolios on one side combine into
 * one line (quantity-weighted); when some are long and some short, each gets its own line.
 */
export function positionLines(rows: PositionLike[], instrumentId: number): PriceLine[] {
  const mine = rows.filter((p) => p.instrument_id === String(instrumentId) && p.net_qty !== 0);
  const line = (ps: PositionLike[]): PriceLine => {
    const gross = ps.reduce((s, p) => s + Math.abs(p.net_qty), 0);
    return { price: ps.reduce((s, p) => s + Math.abs(p.net_qty) * p.avg_cost, 0) / gross, title: `Entry ${ps.reduce((s, p) => s + p.net_qty, 0)}` };
  };
  if (mine.length === 0) return [];
  if (mine.every((p) => p.net_qty > 0) || mine.every((p) => p.net_qty < 0)) return [line(mine)];
  return mine.map((p) => line([p]));
}
