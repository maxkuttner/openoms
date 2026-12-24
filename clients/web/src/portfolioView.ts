// Pure logic for the Positions page: which book it opens on, each position's
// share of exposure, what the Total leaves out, and how its numbers are rounded.

import type { Money } from "./money.ts";

type Book = { portfolio_id: string; code: string; can_view?: boolean };

/** The portfolio a page opens on: the first one the user may view, or null. */
export function pickDefaultPortfolio(portfolios: { portfolio_id: string; can_view?: boolean }[]): string | null {
  return portfolios.find((p) => p.can_view !== false)?.portfolio_id ?? null;
}

/**
 * The book the Positions page shows: the one named in the URL (?book=CODE), else the
 * one last picked, else the first viewable. A code or id the user may not view is ignored.
 */
export function pickBook(books: Book[], fromUrl: string | null, remembered: string | null): string | null {
  const viewable = books.filter((b) => b.can_view !== false);
  const find = (key: string | null) =>
    key ? viewable.find((b) => b.code === key || b.portfolio_id === key)?.portfolio_id ?? null : null;
  return find(fromUrl) ?? find(remembered) ?? viewable[0]?.portfolio_id ?? null;
}

type Exposed = { instrument_id: string; instrument_symbol?: string | null; currency: string; net_qty?: number; market_value: Money | null };

/**
 * Each priced position's share of gross exposure (|market value|), in percent
 * with one decimal. With a base currency the shares are of the base-currency
 * gross, and a position with no rate gets null. Without one, each position's
 * share is of its own currency's gross: currencies are never mixed. Unpriced
 * positions get null: their share is unknown, not zero.
 */
export function exposureShares(rows: Exposed[], baseCurrency: string | null = null): Map<string, number | null> {
  const value = (r: Exposed) => (r.market_value === null ? null : baseCurrency === null ? r.market_value.amount : r.market_value.base?.amount ?? null);
  const group = (r: Exposed) => (baseCurrency === null ? r.currency : baseCurrency);
  const gross = new Map<string, number>();
  for (const r of rows) {
    const v = value(r);
    if (v !== null) gross.set(group(r), (gross.get(group(r)) ?? 0) + Math.abs(v));
  }
  const out = new Map<string, number | null>();
  for (const r of rows) {
    const v = value(r);
    const g = gross.get(group(r)) ?? 0;
    out.set(r.instrument_id, v === null || g === 0 ? null : Math.round((Math.abs(v) / g) * 1000) / 10);
  }
  return out;
}

/**
 * What the base-currency Total leaves out, by name: "MSFT (no price)",
 * "SAP (no EUR→USD rate)". Flat positions are never left out of the value.
 */
export function leftOutOfTotal(rows: Exposed[], baseCurrency: string): string[] {
  const out: string[] = [];
  for (const r of rows) {
    if (r.net_qty === 0) continue;
    const name = r.instrument_symbol ?? r.instrument_id;
    if (r.market_value === null) out.push(`${name} (no price)`);
    else if (r.market_value.base === null) out.push(`${name} (no ${r.currency}→${baseCurrency} rate)`);
  }
  return out;
}

const fmt = (n: number, min: number, max: number) => {
  const v = n.toLocaleString("en-US", { minimumFractionDigits: min, maximumFractionDigits: max });
  return /^-0(\.0*)?$/.test(v) ? v.slice(1) : v;
};
const ok = (n: number | null | undefined): n is number => n !== null && n !== undefined && Number.isFinite(n);

/** A quantity: up to 8 decimals, trailing zeros dropped (3.8299999999999272 → "3.83"). */
export const fmtQty = (n: number | null | undefined): string => (ok(n) ? fmt(n, 0, 8) : "—");
/** A price: at least 2 decimals, up to 8. */
export const fmtPrice = (n: number | null | undefined): string => (ok(n) ? fmt(n, 2, 8) : "—");
/** A money amount: 2 decimals with thousands separators; "—" for unknown, never 0. */
export const fmtAmount = (n: number | null | undefined): string => (ok(n) ? fmt(n, 2, 2) : "—");
