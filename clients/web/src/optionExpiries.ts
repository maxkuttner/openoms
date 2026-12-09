/** Quick expiry targets: the nearest listed date, then the first listed date at least this far out. */
export const QUICK_TARGETS: { tag: string; days?: number; months?: number }[] = [
  { tag: "Next" },
  { tag: "1W", days: 7 },
  { tag: "1M", months: 1 },
  { tag: "3M", months: 3 },
  { tag: "6M", months: 6 },
];

export type QuickExpiry = { tag: string; date: string };

/** Today as "YYYY-MM-DD" in UTC. */
export function todayUtc(now: Date = new Date()): string {
  return now.toISOString().slice(0, 10);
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
  return `${q.tag} · ${q.date.slice(5)}`;
}
