import { shortDate } from "./underlyingPrice.ts";
/** Quick expiry targets: the nearest listed date, then the first listed date at least this far out. */
export const QUICK_TARGETS: { tag: string; days?: number; months?: number }[] = [
  { tag: "Next" },
  { tag: "1W", days: 7 },
  { tag: "1M", months: 1 },
  { tag: "3M", months: 3 },
  { tag: "6M", months: 6 },
];

export type QuickExpiry = { tag: string; date: string };

/** Today as "YYYY-MM-DD" in New York. US options expire at the New York close. */
export function todayNy(now: Date = new Date()): string {
  return new Intl.DateTimeFormat("en-CA", { timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit" }).format(now);
}

/** A calendar day as "YYYY-MM-DD" from its local parts (no time zone shift). */
export function toIso(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

/** "YYYY-MM-DD" as a local date at midnight. */
export function fromIso(s: string): Date {
  const [y, m, d] = s.split("-").map(Number);
  return new Date(y, m - 1, d);
}

function parts(date: string): [number, number, number] {
  const [y, m, d] = date.split("-").map(Number);
  return [y, m, d];
}

function iso(ms: number): string {
  return new Date(ms).toISOString().slice(0, 10);
}

function addDays(date: string, n: number): string {
  const [y, m, d] = parts(date);
  return iso(Date.UTC(y, m - 1, d + n));
}

/** Add months in UTC. The day stops at the month end (01-31 plus 1 month is 02-28). */
export function addMonths(date: string, n: number): string {
  const [y, m, d] = parts(date);
  const last = new Date(Date.UTC(y, m - 1 + n + 1, 0)).getUTCDate();
  return iso(Date.UTC(y, m - 1 + n, Math.min(d, last)));
}

/** The quick buttons for the listed expiries. A tag with no date, or a date an earlier tag has, is left out. */
export function quickExpiries(listed: string[], today: string): QuickExpiry[] {
  const dates = [...new Set(listed)].filter((d) => d >= today).sort();
  const out: QuickExpiry[] = [];
  for (const t of QUICK_TARGETS) {
    const target = t.days !== undefined ? addDays(today, t.days) : t.months !== undefined ? addMonths(today, t.months) : today;
    const date = dates.find((d) => d >= target);
    if (date && !out.some((q) => q.date === date)) out.push({ tag: t.tag, date });
  }
  return out;
}

/** "1W · 12-18": the tag and the month and day. */
export function quickLabel(q: QuickExpiry): string {
  return `${q.tag} · ${shortDate(q.date)}`;
}
