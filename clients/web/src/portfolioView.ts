// Pure logic for the Positions page: which book it opens on, each position's
// share of its currency's exposure, and how its numbers are rounded.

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

type Exposed = { instrument_id: string; currency: string; market_value: number | null };

/**
 * Each priced position's share of gross exposure (|market value|) in its own currency,
 * in percent with one decimal. Currencies are never mixed (no FX). Unpriced
 * positions get null: their share is unknown, not zero.
 */
export function exposureShares(rows: Exposed[]): Map<string, number | null> {
  const gross = new Map<string, number>();
  for (const r of rows) if (r.market_value !== null) gross.set(r.currency, (gross.get(r.currency) ?? 0) + Math.abs(r.market_value));
  const out = new Map<string, number | null>();
  for (const r of rows) {
    const g = gross.get(r.currency) ?? 0;
    out.set(r.instrument_id, r.market_value === null || g === 0 ? null : Math.round((Math.abs(r.market_value) / g) * 1000) / 10);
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
