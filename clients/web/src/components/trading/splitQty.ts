// Port of split_qty in src/allocations/split.rs. Integer maths in units of 1e-8,
// so the parts add up to the total exactly. BigInt keeps products exact.

const SCALE = 1e8;
const MAX_ABS = 1e12;

const units = (q: number) => BigInt(Math.round(q * SCALE));
const fromUnits = (u: bigint) => Number(u) / SCALE;
const inRange = (x: number) => Number.isFinite(x) && Math.abs(x) <= MAX_ABS;

export type SplitLeg = { weight: number; residual?: boolean };

/** Share `count` by weights: floor(count * w / sum), then one each to the largest remainders. */
function largestRemainder(count: bigint, weights: bigint[], fallback: number): bigint[] {
  const out = weights.map(() => 0n);
  if (weights.length === 0 || count <= 0n) return out;
  const sum = weights.reduce((a, b) => a + b, 0n);
  if (sum <= 0n) {
    out[fallback] = count;
    return out;
  }
  const rems: [bigint, number][] = weights.map((w, i) => {
    const p = count * w;
    out[i] = p / sum;
    return [p % sum, i];
  });
  const left = Number(count - out.reduce((a, b) => a + b, 0n));
  // Largest remainder first; equal remainders keep leg order.
  rems.sort((a, b) => (a[0] === b[0] ? a[1] - b[1] : a[0] > b[0] ? -1 : 1));
  for (const [, i] of rems.slice(0, left)) out[i] += 1n;
  return out;
}

/**
 * Split a quantity over the legs in whole lots. The sum equals `total` exactly.
 * The part of a lot that is left goes to the residual leg (the marked one, else the first).
 * Throws a RangeError on a number that is not finite, negative or above 1e12.
 */
export function splitQty(total: number, lot: number | null, legs: SplitLeg[]): number[] {
  const okLot = lot === null || (inRange(lot) && lot >= 0);
  if (!inRange(total) || total < 0 || !okLot || legs.some((l) => !inRange(l.weight) || l.weight < 0)) {
    throw new RangeError("a number is out of range");
  }
  if (legs.length === 0) return [];
  const totalU = units(total);
  const lotU = lot !== null && units(lot) > 0n ? units(lot) : 1n;
  const marked = legs.findIndex((l) => l.residual);
  const res = marked < 0 ? 0 : marked;
  const lots = largestRemainder(totalU / lotU, legs.map((l) => units(l.weight)), res);
  const parts = lots.map((n) => n * lotU);
  parts[res] += totalU % lotU;
  return parts.map(fromUnits);
}
