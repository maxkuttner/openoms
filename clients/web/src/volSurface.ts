// The term structure and the volatility surface, from the IVs an IV sweep stored
// (GET /instruments/{id}/options/surface).

export type SweepState = "queued" | "running" | "done" | "failed";

export interface SweepStatus {
  state: SweepState;
  started_at: string;
  finished_at: string | null;
  expiries_done: number;
  expiries: number;
  points: number;
  unpriced: number;
  error: string | null;
}

export interface IvPoint {
  instrument_id: number;
  expiry: string;
  expires_at: string;
  strike: number;
  kind: "CALL" | "PUT";
  iv: number;
  from: "mid" | "last";
  spot: number;
  delayed: boolean;
  observed_at: string;
}

export interface Surface {
  points: IvPoint[];
  sweep: SweepStatus | null;
}

export interface ExpiryIvs {
  expiry: string;
  /** Calendar days to the expiry instant. */
  days: number;
  /** The underlying's price the sweep used for this expiry. */
  spot: number;
  /** One IV per strike, ascending (a strike priced on both sides averages them). */
  strikes: { strike: number; iv: number }[];
}

const DAY_MS = 86_400_000;

function median(xs: number[]): number {
  const s = [...xs].sort((a, b) => a - b);
  const m = Math.floor(s.length / 2);
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
}

/** The points grouped by expiry, nearest first. */
export function byExpiry(points: IvPoint[], now: Date): ExpiryIvs[] {
  const groups = new Map<string, IvPoint[]>();
  for (const p of points) groups.set(p.expiry, [...(groups.get(p.expiry) ?? []), p]);
  return [...groups.entries()]
    .map(([expiry, ps]) => {
      const perStrike = new Map<number, number[]>();
      for (const p of ps) perStrike.set(p.strike, [...(perStrike.get(p.strike) ?? []), p.iv]);
      const strikes = [...perStrike.entries()]
        .map(([strike, ivs]) => ({ strike, iv: ivs.reduce((a, b) => a + b, 0) / ivs.length }))
        .sort((a, b) => a.strike - b.strike);
      return {
        expiry,
        days: (Date.parse(ps[0].expires_at) - now.getTime()) / DAY_MS,
        spot: median(ps.map((p) => p.spot)),
        strikes,
      };
    })
    .sort((a, b) => a.expiry.localeCompare(b.expiry));
}

/** The IV at `strike`, linear between the two strikes around it. Outside the priced
 *  strikes: the nearest end's IV within `slack` of it, else null. */
export function ivAt(e: ExpiryIvs, strike: number, slack = 0): number | null {
  const s = e.strikes;
  if (s.length === 0) return null;
  const eps = 1e-9 * Math.max(1, Math.abs(strike)); // 1.1 × 100 is 110.00000000000001
  const [lo, hi] = [s[0], s[s.length - 1]];
  if (strike < lo.strike - eps) return lo.strike - strike <= slack ? lo.iv : null;
  if (strike > hi.strike + eps) return strike - hi.strike <= slack ? hi.iv : null;
  for (let i = 0; i < s.length; i++) {
    if (Math.abs(s[i].strike - strike) <= eps) return s[i].iv;
    if (s[i].strike > strike) {
      const a = s[i - 1], b = s[i];
      return a.iv + ((b.iv - a.iv) * (strike - a.strike)) / (b.strike - a.strike);
    }
  }
  return null;
}

export interface TermPoint {
  expiry: string;
  days: number;
  /** The at-the-money IV: interpolated at the spot. */
  atmIv: number;
}

/** The at-the-money IV of each expiry the spot falls within. */
export function termStructure(expiries: ExpiryIvs[]): TermPoint[] {
  return expiries.flatMap((e) => {
    const atmIv = ivAt(e, e.spot);
    return atmIv === null ? [] : [{ expiry: e.expiry, days: e.days, atmIv }];
  });
}

/** Strike as a share of the spot, the surface's columns. */
export const MONEYNESS = [0.8, 0.85, 0.9, 0.95, 1, 1.05, 1.1, 1.15, 1.2];

export interface SurfaceRow {
  expiry: string;
  days: number;
  /** IV per MONEYNESS column, null where no priced strikes surround it. */
  cells: (number | null)[];
}

/** How far past the outermost swept strike a column may read its IV, as a share of the
 *  spot: the strike nearest 120 % may be listed just below it. */
export const EDGE_SLACK = 0.025;

/** The surface: one row per expiry, one IV per moneyness column. */
export function surfaceGrid(expiries: ExpiryIvs[], moneyness: number[] = MONEYNESS): SurfaceRow[] {
  return expiries.map((e) => ({
    expiry: e.expiry, days: e.days,
    cells: moneyness.map((m) => ivAt(e, m * e.spot, EDGE_SLACK * e.spot)),
  }));
}

/** The lowest and highest IV among the cells, for the colour scale; null when none. */
export function ivRange(rows: SurfaceRow[]): [number, number] | null {
  const all = rows.flatMap((r) => r.cells.filter((c): c is number => c !== null));
  return all.length ? [Math.min(...all), Math.max(...all)] : null;
}
