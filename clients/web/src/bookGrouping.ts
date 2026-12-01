// Order book grouping by tick-size multiples, done in the browser. Pure.
import type { Book } from "./marketData.ts";

export type GroupedLevel = { price: number; size: number; total: number };
export type GroupedBook = { bids: GroupedLevel[]; asks: GroupedLevel[]; spread: number | null; spreadPct: number | null };

const EPS = 1e-9;
/** Float slack for price/step, relative to its magnitude. */
const slack = (x: number) => Math.max(EPS, 1e-15 * Math.abs(x));

/** Decimal places of `step` (0.05 -> 2), so grouped prices print without float noise. */
export function decimals(step: number): number {
  let d = 0;
  while (d < 10 && Math.abs(Math.round(step * 10 ** d) - step * 10 ** d) > EPS) d++;
  return d;
}

/** [1,2,5,10,50,100] x tick. */
export function groupSteps(tick: number): number[] {
  const d = decimals(tick) + 2;
  return [1, 2, 5, 10, 50, 100].map((m) => Number((m * tick).toFixed(d)));
}

/** Per-listing latch for the inferred tick: the finest seen, never coarser (levels come and go). */
export function latchTick(prev: number | null, inferred: number): number {
  return prev === null ? inferred : Math.min(prev, inferred);
}

/** A step derived from the finest price precision in the book, when the instrument has no tick size. */
export function inferTick(book: Book): number {
  let d = 0;
  for (const l of [...book.bids, ...book.asks]) d = Math.max(d, Math.min(8, decimals(l.price)));
  return 10 ** -d;
}

function group(levels: Book["bids"], step: number, round: (x: number) => number, side: "base" | "quote"): GroupedLevel[] {
  const d = decimals(step);
  const out: GroupedLevel[] = [];
  for (const l of levels) {
    const price = Number((round(l.price / step) * step).toFixed(d));
    const size = side === "quote" ? l.size * l.price : l.size;
    const last = out[out.length - 1];
    if (last && last.price === price) last.size += size;
    else out.push({ price, size, total: 0 });
  }
  let total = 0;
  for (const l of out) l.total = total += l.size;
  return out;
}

/** Bids floor to `step`, asks ceil; sizes summed per bucket, totals from the best level outward.
 *  `quote` sizes are in quote currency (size x price). Spread comes from the ungrouped best levels. */
export function groupBook(book: Book, step: number, side: "base" | "quote"): GroupedBook {
  const bids = group(book.bids, step, (x) => Math.floor(x + slack(x)), side);
  const asks = group(book.asks, step, (x) => Math.ceil(x - slack(x)), side);
  const bb = book.bids[0]?.price;
  const ba = book.asks[0]?.price;
  if (bb === undefined || ba === undefined) return { bids, asks, spread: null, spreadPct: null };
  const spread = ba - bb;
  return { bids, asks, spread, spreadPct: (spread / ((ba + bb) / 2)) * 100 };
}
