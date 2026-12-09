// Pure logic for the Data feeds board (Admin → Connectivity → Data feeds) and
// the price provenance labels on Positions. No React, so `node --test` loads it.

import type { SaveVenueSources, SourceStatus, VenueProduct, VenueSources } from "./api/types.ts";

/** Each venue's edit, keyed by venue code. */
export type Edits = Record<string, RowEdit>;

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

/** One row's edit: the product order and which products are turned off. */
export interface RowEdit {
  order: string[];
  disabled: string[];
}

/** Can be put in use: a source exists for it and it prices this market. */
export function addable(p: VenueProduct): boolean {
  return p.available !== false && p.kind !== "different_market";
}

/** The row as saved. A product that cannot be used counts as off, whatever its stored flag. */
export function savedState(row: VenueSources): RowEdit {
  return { order: initialOrder(row), disabled: row.products.filter((p) => !p.enabled || !addable(p)).map((p) => p.code) };
}

/** The sources a venue uses, best first: its order without the ones turned off. */
export function inUse(e: RowEdit): string[] {
  return e.order.filter((c) => !e.disabled.includes(c));
}

/** In-use first (in `used` order), then everything else in its current order. */
function withUsed(e: RowEdit, used: string[]): RowEdit {
  return { order: [...used, ...e.order.filter((c) => !used.includes(c))], disabled: e.disabled.filter((c) => !used.includes(c)).concat(e.order.filter((c) => !used.includes(c) && !e.disabled.includes(c))) };
}

/** Put `code` in use, last. */
export function addSource(e: RowEdit, code: string): RowEdit {
  return withUsed(e, [...inUse(e).filter((c) => c !== code), code]);
}

/** Take `code` out of use: it is turned off and goes back to the picker. */
export function removeSource(e: RowEdit, code: string): RowEdit {
  return withUsed(e, inUse(e).filter((c) => c !== code));
}

/** Move the in-use source at `from` to `to` (drag and drop). */
export function reorderSource(e: RowEdit, from: number, to: number): RowEdit {
  const used = inUse(e);
  if (from < 0 || from >= used.length || to < 0 || to >= used.length) return e;
  const next = used.slice();
  const [m] = next.splice(from, 1);
  next.splice(to, 0, m);
  return withUsed(e, next);
}

/** The picker's groups for a venue: what can be added now, what is listed only, and different markets. */
export function spareGroups(row: VenueSources, e: RowEdit): { ready: VenueProduct[]; listed: VenueProduct[]; other: VenueProduct[] } {
  const used = inUse(e);
  const spare = row.products.filter((p) => !used.includes(p.code));
  return {
    ready: spare.filter(addable),
    listed: spare.filter((p) => p.available === false && p.kind !== "different_market"),
    other: spare.filter((p) => p.kind === "different_market"),
  };
}

/** `disabled` with `code` turned on (removed) or off (added). */
export function toggleProduct(disabled: string[], code: string): string[] {
  return disabled.includes(code) ? disabled.filter((c) => c !== code) : [...disabled, code];
}

/** The row with each product's `enabled` taken from `disabled`. */
export function withDisabled(row: VenueSources, disabled: string[]): VenueSources {
  return { ...row, products: row.products.map((p) => ({ ...p, enabled: !disabled.includes(p.code) })) };
}

/** Not in the venue's order yet: a newly set-up product, off until turned on. */
export function isNew(p: VenueProduct): boolean {
  return p.rank === null;
}

/** PUT body: every product of the row once, in `order`, and the row's disabled ones. */
export function saveBody(row: VenueSources, order: string[]): SaveVenueSources {
  return { order: order.slice(), disabled: row.products.filter((p) => !p.enabled).map((p) => p.code) };
}

const listings = (n: number) => `${n.toLocaleString()} listing${n === 1 ? "" : "s"}`;
const sameSet = (a: string[], b: string[]) => a.length === b.length && a.every((c) => b.includes(c));

/** What saving `after` over `before` does, one line per changed venue. An entry is an order, or an order and disabled set. */
export function changeSummary(
  before: Record<string, string[] | RowEdit>,
  after: Record<string, string[] | RowEdit>,
  venues: VenueSources[],
): string[] {
  const out: string[] = [];
  for (const row of venues) {
    const saved = savedState(row);
    const norm = (e: string[] | RowEdit | undefined, d: RowEdit): RowEdit =>
      e === undefined ? d : Array.isArray(e) ? { order: e, disabled: saved.disabled } : e;
    const b = norm(before[row.venue], saved);
    const a = norm(after[row.venue], b);
    const orderChanged = a.order.join() !== b.order.join();
    if (!orderChanged && sameSet(a.disabled, b.disabled)) continue;
    const name = (p: VenueProduct) => sourceName(p.code, p.provider);
    const from = winner(withDisabled(row, b.disabled), b.order);
    const to = winner(withDisabled(row, a.disabled), a.order);
    const toggled = (codes: string[]) =>
      codes.map((c) => row.products.find((p) => p.code === c)).filter((p): p is VenueProduct => !!p).map(name).join(", ");
    const on = b.disabled.filter((c) => !a.disabled.includes(c));
    const off = a.disabled.filter((c) => !b.disabled.includes(c));
    const toggles = [on.length ? `${toggled(on)} turned on` : "", off.length ? `${toggled(off)} turned off` : ""].filter(Boolean).join(", ");
    if (from && to && from.code !== to.code) {
      // Listings the old winner priced that the new one covers; exact only when the old one covered the whole row.
      const n = Math.min(from.covers, to.covers, row.listings);
      const upTo = from.covers >= row.listings ? "" : "up to ";
      out.push(`${row.label}: ${upTo}${listings(n)} ${n === 1 ? "moves" : "move"} from ${name(from)} to ${name(to)}`);
    } else if (!from && to) {
      const n = Math.min(to.covers, row.listings);
      out.push(`${row.label}: ${listings(n)} ${n === 1 ? "gets" : "get"} prices from ${name(to)}`);
    } else if (from && !to) {
      out.push(`${row.label}: ${toggles || "order changes"}; no source can price it`);
    } else if (to) {
      out.push(`${row.label}: ${toggles || "backup order changes"}, prices stay with ${name(to)}`);
    } else {
      out.push(`${row.label}: ${toggles || "order changes"}, still no source can price it`);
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
  if (usable(p)) return "backup";
  return `no (${p.enabled ? STATUS_TEXT[p.status] : "disabled"})`;
}

export type WarningTone = "muted" | "warn" | "sell";

/** The notes under a venue's name: when no source can price its listings, and for each
 *  derivatives market on it that no enabled product lists contracts for. */
export function rowWarnings(row: VenueSources): { text: string; tone: WarningTone }[] {
  const out: { text: string; tone: WarningTone }[] = [];
  const n = row.products.filter(usable).length;
  // a derivatives market with no contracts loaded yet has nothing to price
  if (n === 0 && row.listings > 0) out.push({ text: "● no price: set up a source", tone: "sell" });
  for (const market of row.contract_markets) {
    const listed = row.products.some((p) => p.enabled && p.contracts.includes(market.kind));
    if (!listed) out.push({ text: `No contract source for ${market.label}: set up a source`, tone: "warn" });
  }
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
  /** Priced at the session's last mark after the venue closed (mark_step "last"). */
  mark_at_close?: boolean;
  no_price_reason: string | null;
}

/** A position's price and where it came from: "IBKR · delayed · 12 s", "close 2026-11-21", or "no price" and why. */
export function priceLabel(p: PriceFields, now: Date): { text: string; sub: string; tone: WarningTone } {
  if (p.mark === null) return { text: "no price", sub: p.no_price_reason ?? "no price", tone: "sell" };
  const parts = [p.mark_source ? sourceName(p.mark_source) : "unknown source"];
  if (p.mark_step === "close") {
    parts.push(p.mark_close_date ? `close ${p.mark_close_date}` : "close");
    return { text: String(p.mark), sub: parts.join(" · "), tone: "muted" };
  }
  if (p.mark_at_close) {
    // the session's last price until its official close is stored: no ticking age
    if (p.mark_delayed) parts.push("delayed");
    parts.push("at close");
    return { text: String(p.mark), sub: parts.join(" · "), tone: p.mark_delayed ? "warn" : "muted" };
  }
  if (p.mark_step === "last") parts.push("last");
  if (p.mark_delayed) parts.push("delayed");
  const ageMs = p.mark_ts ? now.getTime() - new Date(p.mark_ts).getTime() : 0;
  if (p.mark_ts) parts.push(age(ageMs));
  // A live price that hasn't moved for over a minute is worth a second look.
  const stale = ageMs > STALE_MS;
  return { text: String(p.mark), sub: parts.join(" · "), tone: p.mark_delayed || stale ? "warn" : "muted" };
}

/** A live (mid or last) price older than this shows its age in amber. */
const STALE_MS = 60_000;

/** A `/marks` row, as the price fields the Positions price uses, so the trade header
 *  and Positions describe a price the same way. No row yet → no price. */
export type MarkRowLike = {
  price: number | null; step: "mid" | "last" | "close" | null; at_close: boolean; source: string | null;
  delayed: boolean; as_of: string | null; close_date: string | null; no_price_reason: string | null;
};

export function markPriceFields(m: MarkRowLike | null): PriceFields {
  if (!m) {
    return { mark: null, mark_ts: null, mark_step: null, mark_source: null, mark_delayed: false, mark_close_date: null, mark_at_close: false, no_price_reason: null };
  }
  return {
    mark: m.price, mark_ts: m.as_of, mark_step: m.step, mark_source: m.source, mark_delayed: m.delayed,
    mark_close_date: m.close_date, mark_at_close: m.at_close, no_price_reason: m.no_price_reason,
  };
}

/** The price's hover: where it came from and how it was made, one line each. */
export function priceDetails(p: PriceFields): string[] {
  if (p.mark === null) return [`No price: ${p.no_price_reason ?? "no price"}`];
  const how =
    p.mark_step === "close"
      ? `Official close${p.mark_close_date ? ` of ${p.mark_close_date}` : ""}`
      : p.mark_at_close
        ? "Last price of the session (official close not in yet)"
        : p.mark_step === "last"
          ? "Last trade (no two-sided quote)"
          : "Mid of bid and ask";
  const lines = [`Source: ${p.mark_source ? sourceName(p.mark_source) : "unknown"}`, `Price: ${how}`];
  if (p.mark_delayed) lines.push("Delayed data");
  if (p.mark_ts) lines.push(`${p.mark_step === "close" ? "Session closed" : "As of"} ${new Date(p.mark_ts).toLocaleString()}`);
  return lines;
}

/** The slice of the market stream the header price source reads. */
export interface StreamLike {
  book: { delayed: boolean } | null;
  trades: unknown[];
  bar: unknown | null;
  status: { products: { label: string; delayed: boolean }[] } | null;
}

/** "close 2026-12-04" -> "close 12-04" when the date is in `now`'s year. */
function shortClose(sub: string, now: Date): string {
  const y = String(now.getFullYear());
  return sub.replace(/close (\d{4})-(\d{2}-\d{2})/, (m, yr, md) => (yr === y ? `close ${md}` : m));
}

/** The Trade header's "Price source": names the price actually shown. With a live stream
 *  (book, trade or bar) it reads "<source> · live" or "· delayed"; otherwise the stored
 *  mark's label, with a close's year dropped when it is the current year. */
export function headerPriceSource(
  mark: MarkRowLike | null,
  stream: StreamLike,
  now: Date,
): { sub: string; tone: WarningTone; details: string[] } {
  const p = markPriceFields(mark);
  const live = stream.book !== null || stream.trades.length > 0 || stream.bar !== null;
  if (!live) {
    if (p.mark === null) return { sub: "No price", tone: "sell", details: priceDetails(p) };
    const l = priceLabel(p, now);
    return { sub: shortClose(l.sub, now), tone: l.tone, details: priceDetails(p) };
  }
  const first = stream.status?.products[0];
  const name = p.mark !== null && p.mark_step !== "close" && p.mark_source ? sourceName(p.mark_source) : (first?.label ?? "live");
  const delayed = stream.book ? stream.book.delayed : (first?.delayed ?? false);
  const sub = name === "live" ? (delayed ? "live · delayed" : "live") : `${name} · ${delayed ? "delayed" : "live"}`;
  const details = [...(p.mark !== null ? priceDetails(p) : []), "Live stream"];
  return { sub, tone: delayed ? "warn" : "muted", details };
}

/** Totals footnote when some positions have no price; null when every one is priced. */
export function unpricedText(t: { positions: number; unpriced: number }): string | null {
  if (t.unpriced <= 0) return null;
  return `${t.unpriced} of ${t.positions} position${t.positions === 1 ? "" : "s"} without a price`;
}

/** A currency's Day P&L total: a dash, never 0.00, unless some open position has one. */
export function dayPnlTotal(t: { day_pnl: number; day_pnl_missing: number; open: number }): string {
  return t.day_pnl_missing >= t.open ? "—" : t.day_pnl.toFixed(2);
}

export const DAY_PNL_NOTE = "Day P&L uses today's quantity × (price − previous close)";
