// Pure logic for the Data feeds board (Admin → Connectivity → Data feeds) and
// the price provenance labels on Positions. No React, so `node --test` loads it.

import type { SaveVenueSources, SourceStatus, VenueProduct, VenueSources } from "./api/types.ts";

/** Each venue's product order, keyed by venue code. */
export type Orders = Record<string, string[]>;

/** Short display names of the product codes; anything else shows its provider. */
const SHORT: Record<string, string> = {
  BINANCE: "Binance",
  BYBIT: "Bybit",
  OKX: "OKX",
  COINBASE: "Coinbase",
  IBKR_TWS: "IBKR",
  DATABENTO: "Databento",
  ALPACA: "Alpaca",
};

export function sourceName(code: string, provider?: string): string {
  return SHORT[code] ?? provider ?? code;
}

export const STATUS_TEXT: Record<SourceStatus, string> = {
  live: "live",
  delayed: "delayed",
  down: "down",
  stopped: "stopped",
  off: "off",
  not_set_up: "not set up",
  not_subscribed: "not subscribed",
  different_market: "different market",
};

/** Can this product price the venue's listings right now? */
export function usable(p: VenueProduct): boolean {
  return p.enabled && (p.status === "live" || p.status === "delayed") && p.covers > 0;
}

/** Drawn dim and dashed: it cannot price until something is set up or turned on. */
export function dimmed(p: VenueProduct): boolean {
  return !p.enabled || ["off", "not_set_up", "not_subscribed", "different_market"].includes(p.status);
}

/** The row's order as saved: by rank, then the unranked products in server order. */
export function initialOrder(row: VenueSources): string[] {
  const ranked = row.products.filter((p) => p.rank !== null).sort((a, b) => a.rank! - b.rank!);
  const unranked = row.products.filter((p) => p.rank === null);
  return [...ranked, ...unranked].map((p) => p.code);
}

/** `order` with `code` moved one place up (-1) or down (+1); unchanged at either end. */
export function moveProduct(order: string[], code: string, dir: -1 | 1): string[] {
  const i = order.indexOf(code);
  const j = i + dir;
  if (i < 0 || j < 0 || j >= order.length) return order.slice();
  const out = order.slice();
  [out[i], out[j]] = [out[j], out[i]];
  return out;
}

/** The product that prices the venue under `order`: the first usable one, or null. */
export function winner(row: VenueSources, order: string[]): VenueProduct | null {
  for (const code of order) {
    const p = row.products.find((x) => x.code === code);
    if (p && usable(p)) return p;
  }
  return null;
}

/** PUT body: every product of the row once, in `order`, the disabled ones as on the row. */
export function saveBody(row: VenueSources, order: string[]): SaveVenueSources {
  return { order: order.slice(), disabled: row.products.filter((p) => !p.enabled).map((p) => p.code) };
}

const listings = (n: number) => `${n.toLocaleString()} listing${n === 1 ? "" : "s"}`;

/** What saving `after` over `before` does, one line per changed venue. */
export function changeSummary(before: Orders, after: Orders, venues: VenueSources[]): string[] {
  const out: string[] = [];
  for (const row of venues) {
    const b = before[row.venue] ?? initialOrder(row);
    const a = after[row.venue] ?? b;
    if (a.join() === b.join()) continue;
    const from = winner(row, b);
    const to = winner(row, a);
    if (from && to && from.code !== to.code) {
      const n = Math.min(to.covers, row.listings);
      out.push(
        `${row.label}: ${listings(n)} ${n === 1 ? "moves" : "move"} from ${sourceName(from.code, from.provider)} to ${sourceName(to.code, to.provider)}`,
      );
    } else if (to) {
      out.push(`${row.label}: backup order changes, prices stay with ${sourceName(to.code, to.provider)}`);
    } else {
      out.push(`${row.label}: order changes, still no source can price it`);
    }
  }
  return out;
}

/** Chip coverage: "6/6", "264 listings" for a venue's own feed, or "covers none". */
export function coverText(row: VenueSources, p: VenueProduct): string {
  if (p.covers === 0) return "covers none";
  if (row.exclusive) return listings(p.covers);
  return `${p.covers.toLocaleString()}/${row.listings.toLocaleString()}`;
}

/** Details panel "Prices now" under `order`. */
export function pricesNow(row: VenueSources, order: string[], p: VenueProduct): string {
  if (winner(row, order)?.code === p.code) return listings(Math.min(p.covers, row.listings));
  if (p.status === "different_market") return "never (different market)";
  if (usable(p)) return "backup relay";
  return `no (${p.enabled ? STATUS_TEXT[p.status] : "disabled"})`;
}

export type WarningTone = "muted" | "warn" | "sell";

/** The notes under a venue's name: own feed only, no backup, or no price at all. */
export function rowWarnings(row: VenueSources): { text: string; tone: WarningTone }[] {
  const out: { text: string; tone: WarningTone }[] = [];
  const n = row.products.filter(usable).length;
  if (row.exclusive) out.push({ text: "exchange's own feed only", tone: "muted" });
  else if (n === 1) out.push({ text: "⚠ no backup relay", tone: "warn" });
  if (n === 0) out.push({ text: "● no price: set up a source", tone: "sell" });
  return out;
}

/** "12 s", "5 min", "3 h", "2 d". */
export function age(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h`;
  return `${Math.floor(s / 86400)} d`;
}

export interface PriceFields {
  mark: number | null;
  mark_ts: string | null;
  mark_step: "mid" | "last" | "close" | null;
  mark_source: string | null;
  mark_delayed: boolean;
  mark_close_date: string | null;
  no_price_reason: string | null;
}

/** A position's price and where it came from: "IBKR · delayed · 12 s", "close 2026-11-21", or "no price" and why. */
export function priceLabel(p: PriceFields, now: Date): { text: string; sub: string; tone: WarningTone } {
  if (p.mark === null) return { text: "no price", sub: p.no_price_reason ?? "no price", tone: "sell" };
  if (p.mark_step === "close") {
    return { text: String(p.mark), sub: p.mark_close_date ? `close ${p.mark_close_date}` : "close", tone: "muted" };
  }
  const parts = [p.mark_source ? sourceName(p.mark_source) : "unknown source"];
  if (p.mark_step === "last") parts.push("last");
  if (p.mark_delayed) parts.push("delayed");
  if (p.mark_ts) parts.push(age(now.getTime() - new Date(p.mark_ts).getTime()));
  return { text: String(p.mark), sub: parts.join(" · "), tone: p.mark_delayed ? "warn" : "muted" };
}

/** Totals footnote when some positions have no price; null when every one is priced. */
export function unpricedText(t: { positions: number; unpriced: number }): string | null {
  if (t.unpriced <= 0) return null;
  return `${t.unpriced} of ${t.positions} position${t.positions === 1 ? "" : "s"} without a price`;
}

export const DAY_PNL_NOTE = "Day P&L uses today's quantity × (price − previous close)";
