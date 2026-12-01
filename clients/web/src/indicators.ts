// Chart indicators, computed in the browser from the candles on screen.
// Every function returns one value per input, null where it is not defined yet.

/** Simple moving average of the last `n` closes. */
export function sma(closes: number[], n: number): (number | null)[] {
  let sum = 0;
  return closes.map((c, i) => {
    sum += c;
    if (i >= n) sum -= closes[i - n];
    return i >= n - 1 ? sum / n : null;
  });
}

/** Exponential moving average (k = 2/(n+1)), seeded with the SMA of the first `n` closes. */
export function ema(closes: number[], n: number): (number | null)[] {
  const k = 2 / (n + 1);
  const seed = sma(closes, n);
  let prev: number | null = null;
  return closes.map((c, i) => {
    if (seed[i] === null) return null;
    prev = prev === null ? seed[i] : c * k + prev * (1 - k);
    return prev;
  });
}

/**
 * Volume-weighted average price on typical price (high+low+close)/3, restarting whenever
 * `sessionStart(t)` changes. Null until the session has traded volume.
 */
export function vwap(candles: { time: number; high: number; low: number; close: number; volume: number }[], sessionStart: (t: number) => number): (number | null)[] {
  let session = NaN;
  let pv = 0;
  let vol = 0;
  return candles.map((k) => {
    const s = sessionStart(k.time);
    if (s !== session) { session = s; pv = 0; vol = 0; }
    pv += ((k.high + k.low + k.close) / 3) * k.volume;
    vol += k.volume;
    return vol > 0 ? pv / vol : null;
  });
}
