// Pure logic of the Algo section and the algo rows in the blotter.
import { fmtNum } from "./allocations.ts";
import type { AlgoRequest, AlgoView } from "./api/types.ts";

export type AlgoKind = "twap" | "vwap" | "pov";
export const ALGO_KINDS: { value: AlgoKind; label: string }[] = [
  { value: "twap", label: "TWAP" },
  { value: "vwap", label: "VWAP" },
  { value: "pov", label: "POV" },
];

/** Limits of the server (algos::schedule). */
export const MAX_WINDOW_HOURS = 24;
export const MIN_SLICE_SECS = 10;
export const DEFAULT_SLICE_SECS = 60;
export const MAX_PERCENT = 50;

/** The ticket's fields. Times are `datetime-local` text; "" start means now. */
export type AlgoForm = {
  kind: AlgoKind | "none";
  start: string;
  end: string;
  sliceSecs: string;
  percent: string;
  completeAtEnd: boolean;
};

export const EMPTY_ALGO: AlgoForm = { kind: "none", start: "", end: "", sliceSecs: "", percent: "", completeAtEnd: false };

const time = (s: string) => (s.trim() === "" ? NaN : new Date(s).getTime());
const sliceSecs = (f: AlgoForm) => (f.sliceSecs.trim() === "" ? DEFAULT_SLICE_SECS : Number(f.sliceSecs));

/** Window length in seconds from the start (or now) to the end; NaN when a time is missing. */
export function windowSecs(f: AlgoForm, now: number): number {
  const start = f.start.trim() === "" ? now : time(f.start);
  return (time(f.end) - start) / 1000;
}

/** Slices that fit in the window. */
export function sliceCount(f: AlgoForm, now: number): number {
  const w = windowSecs(f, now);
  const s = sliceSecs(f);
  return w > 0 && s > 0 ? Math.floor(w / s) : 0;
}

/** Percent text to the fraction the server wants: 10 is 0.1. */
export function percentToFraction(percent: string): number {
  return Number((Number(percent) / 100).toPrecision(12));
}

/** Everything wrong with the form, in the order of the server's checks. Empty when it can be sent. */
export function algoErrors(f: AlgoForm, now: number): string[] {
  if (f.kind === "none") return [];
  const out: string[] = [];
  const start = f.start.trim() === "" ? now : time(f.start);
  const end = time(f.end);
  const slice = sliceSecs(f);
  if (Number.isNaN(start)) out.push("Enter a valid start time.");
  if (Number.isNaN(end)) out.push("Enter an end time.");
  if (!Number.isNaN(start) && !Number.isNaN(end)) {
    const window = (end - start) / 1000;
    if (end <= start) out.push("The end must be after the start.");
    else if (end <= now) out.push("The end must be in the future.");
    else if (window > MAX_WINDOW_HOURS * 3600) out.push(`The window must be at most ${MAX_WINDOW_HOURS} hours.`);
    else if (Number.isFinite(slice) && slice >= MIN_SLICE_SECS && window / 2 < slice) out.push("The window must hold at least 2 slices.");
  }
  if (Number.isFinite(slice) && !Number.isInteger(slice)) out.push("The slice interval must be whole seconds.");
  else if (!Number.isFinite(slice) || slice < MIN_SLICE_SECS) out.push(`The slice interval must be at least ${MIN_SLICE_SECS} seconds.`);
  const p = Number(f.percent);
  if (f.kind === "pov") {
    if (f.percent.trim() === "") out.push("Enter a participation percent.");
    else if (!(p > 0 && p <= MAX_PERCENT)) out.push(`Participation must be above 0 and at most ${MAX_PERCENT} %.`);
  } else if (f.percent.trim() !== "") {
    out.push("Participation is only for POV.");
  }
  return out;
}

/** The request for the form, or null when no algo is chosen or the end is not a time. */
export function algoBody(f: AlgoForm): AlgoRequest | null {
  if (f.kind === "none") return null;
  const end = time(f.end);
  if (Number.isNaN(end)) return null;
  const start = time(f.start);
  return {
    kind: f.kind,
    start_at: Number.isNaN(start) ? undefined : new Date(start).toISOString(),
    end_at: new Date(end).toISOString(),
    slice_secs: sliceSecs(f),
    participation: f.kind === "pov" ? percentToFraction(f.percent) : undefined,
    complete_at_end: f.completeAtEnd,
  };
}

/** An algo needs a plain market or limit order: no stop, trailing stop, bracket, OCO or block plan. */
export function algoOffered(orderType: string, advanced: { takeProfit: string; oco: boolean }, hasPlan: boolean): boolean {
  if (orderType !== "market" && orderType !== "limit") return false;
  return !advanced.takeProfit && !advanced.oco && !hasPlan;
}

/** `datetime-local` text for a time, in the local zone, rounded to the minute. */
export function localInput(ms: number): string {
  const d = new Date(Math.round(ms / 60000) * 60000);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
}

export type QuickEnd = "15m" | "1h" | "eod";
export const QUICK_ENDS: { value: QuickEnd; label: string }[] = [
  { value: "15m", label: "15 m" },
  { value: "1h", label: "1 h" },
  { value: "eod", label: "End of day (local)" },
];

/** The end time for a quick pick, counted from the start (or now). End of day is 23:59 local. */
export function quickEnd(pick: QuickEnd, f: AlgoForm, now: number): string {
  const from = f.start.trim() === "" ? now : time(f.start);
  if (Number.isNaN(from)) return "";
  if (pick === "15m") return localInput(from + 15 * 60000);
  if (pick === "1h") return localInput(from + 3600000);
  const d = new Date(from);
  d.setHours(23, 59, 0, 0);
  return localInput(d.getTime());
}

/** "90 s", "15 min", "1 h 30 min". */
export function durationLabel(secs: number): string {
  if (!(secs > 0)) return "";
  if (secs < 120) return `${Math.round(secs)} s`;
  const mins = Math.round(secs / 60);
  if (mins < 60) return `${mins} min`;
  const h = Math.floor(mins / 60);
  return mins % 60 ? `${h} h ${mins % 60} min` : `${h} h`;
}

/** What happens to the unfilled rest at the end of the window, for the confirm text. */
export function endNote(completeAtEnd: boolean): string {
  return completeAtEnd
    ? "the rest is sent as one market order at the end"
    : "the rest is canceled at the end";
}

/** The server's refusals, with a hint what to do. Other text passes through. */
export function algoRefusalText(message: string): string {
  const m = message.toLowerCase();
  if (m.includes("no fresh price")) return `${message}. There is no recent quote, so the arrival price is unknown. Try again when quotes are flowing.`;
  if (m.includes("no volume data")) return `${message}. POV needs volume. Use TWAP instead.`;
  if (m.includes("vwap window must end inside one session")) return `${message}. End the window before the session closes, or use TWAP.`;
  if (m.includes("spread or multi-leg")) return `${message}. Algo orders are for single instruments.`;
  return message;
}

/** What the VWAP curve source means. */
export function curveNote(source: string): string {
  return source === "history"
    ? "The slices follow the median volume of recent sessions."
    : "No volume history: the slices follow the built-in curve, heavy at the open and the close.";
}

/** "40% · 4 of 10". */
export function progressLabel(view: Pick<AlgoView, "progress" | "filled_qty">, qty: number): string {
  return `${Math.round(view.progress * 100)}% · ${fmtNum(view.filled_qty)} of ${fmtNum(qty)}`;
}

/** "+12.5 bps"; empty when there is no fill yet. Positive is a cost. */
export function slippageLabel(bps: number | null | undefined): string {
  if (bps === null || bps === undefined || !Number.isFinite(bps)) return "";
  const v = bps.toFixed(1);
  return `${bps > 0 && v !== "0.0" ? "+" : ""}${v === "-0.0" ? "0.0" : v} bps`;
}

/** The blotter calls a running algo parent "working", not "armed". */
export function parentStatusLabel(status: string, algo: unknown): string {
  return algo && status === "armed" ? "working" : status;
}

export type Grouped<T> = { row: T; children: T[] };

/** Children of an algo parent go under it. Other rows, and children whose parent is not listed, stay top level. */
export function groupChildren<T extends { order_id: string; parent_order_id?: string | null; algo?: unknown }>(rows: T[]): Grouped<T>[] {
  const parents = new Set(rows.filter((r) => r.algo).map((r) => r.order_id));
  const kids = new Map<string, T[]>();
  for (const r of rows) {
    if (r.parent_order_id && parents.has(r.parent_order_id)) {
      kids.set(r.parent_order_id, [...(kids.get(r.parent_order_id) ?? []), r]);
    }
  }
  return rows
    .filter((r) => !(r.parent_order_id && parents.has(r.parent_order_id)))
    .map((r) => ({ row: r, children: kids.get(r.order_id) ?? [] }));
}
