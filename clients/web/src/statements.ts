// Pure logic of the statements page: paths, finished days, and the note of a line with no close.
import { fmtNum } from "./allocations.ts";
import type { StatementLine } from "./api/types.ts";

export type Section = "summary" | "positions" | "trades" | "fees";
export const SECTIONS: { value: Section; label: string }[] = [
  { value: "summary", label: "Summary" },
  { value: "positions", label: "Positions" },
  { value: "trades", label: "Trades" },
  { value: "fees", label: "Fees" },
];
export type RangeKind = "trades" | "fees";

/** The longest export range, in days, both ends counted (the server's limit). */
export const MAX_RANGE_DAYS = 366;

const DAY = /^\d{4}-\d{2}-\d{2}$/;
const DAY_MS = 86_400_000;

const dayMs = (d: string) => (DAY.test(d) ? Date.parse(`${d}T00:00:00Z`) : NaN);
const dayText = (ms: number) => new Date(ms).toISOString().slice(0, 10);

export const statementPath = (portfolioId: string, date: string): string =>
  `/portfolios/${portfolioId}/statement?${new URLSearchParams({ date })}`;

export const csvPath = (portfolioId: string, date: string, section: Section): string =>
  `/portfolios/${portfolioId}/statement?${new URLSearchParams({ date, format: "csv", section })}`;

export const rangeCsvPath = (portfolioId: string, kind: RangeKind, from: string, to: string): string =>
  `/portfolios/${portfolioId}/exports/${kind}?${new URLSearchParams({ from, to, format: "csv" })}`;

/** The UTC day before today, as `YYYY-MM-DD`. */
export const lastFinishedDay = (now: Date | number): string => dayText(Math.floor(new Date(now).getTime() / DAY_MS) * DAY_MS - DAY_MS);

/** A valid day that is over: today and later are not finished. */
export function isFinished(date: string, now: Date | number): boolean {
  const ms = dayMs(date);
  return !Number.isNaN(ms) && dayText(ms) === date && date <= lastFinishedDay(now);
}

/** The Load button is on for a chosen portfolio and a finished day. */
export const canLoad = (portfolioId: string | null, date: string, now: Date | number): boolean => portfolioId !== null && isFinished(date, now);

/** What is wrong with an export range, or null. */
export function rangeProblem(from: string, to: string, now: Date | number): string | null {
  if (!isFinished(from, now) || !isFinished(to, now)) return "Pick finished UTC days for both dates.";
  if (from > to) return "The first day must not be after the last day.";
  if ((dayMs(to) - dayMs(from)) / DAY_MS >= MAX_RANGE_DAYS) return `The range is at most ${MAX_RANGE_DAYS} days.`;
  return null;
}

/** The reason a line has no value, or "" when it is fully priced. Never a number. */
export function lineNote(line: Pick<StatementLine, "no_price_reason" | "close_px" | "unrealized_close" | "total_pnl" | "close_qty">): string {
  if (line.no_price_reason) return line.no_price_reason;
  if (line.close_qty !== 0 && (line.close_px == null || line.unrealized_close == null || line.total_pnl == null)) return "no stored close";
  return "";
}

/** A money amount with 2 decimals and the currency; an em dash for a missing value (never 0). */
export function fmtMoney(n: number | null | undefined, currency: string): string {
  if (n === null || n === undefined || !Number.isFinite(n)) return "—";
  const v = n.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  return `${v === "-0.00" ? "0.00" : v} ${currency}`;
}

/** A price or quantity, or an em dash. */
export const fmtOpt = (n: number | null | undefined): string => (n === null || n === undefined || !Number.isFinite(n) ? "—" : fmtNum(n));

/** "settlement 2026-12-07"; empty when there is no close. */
export function closeText(kind: string | null | undefined, date: string | null | undefined): string {
  return [kind?.replace("_", " "), date].filter(Boolean).join(" ");
}

/** Colour class of a P&L: gain buy-coloured, loss sell-coloured. */
export const pnlClass = (n: number | null | undefined): string => (n == null || n === 0 || !Number.isFinite(n) ? "" : n > 0 ? "text-buy" : "text-sell");

/** "fee currency amount" pairs of a summary line. */
export const feesText = (fees: [string, number][]): string => fees.map(([c, a]) => fmtMoney(a, c)).join(", ") || "none";
