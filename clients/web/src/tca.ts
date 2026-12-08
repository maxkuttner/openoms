// Pure logic of the TCA pages: labels, paths, and the reason a number is missing.
import { slippageLabel } from "./algos.ts";
import type { OrderTca, TcaPending, TcaRow } from "./api/types.ts";

export type TcaGroup = "strategy" | "portfolio" | "order";
export const GROUPS: { value: TcaGroup; label: string }[] = [
  { value: "strategy", label: "Strategy" },
  { value: "portfolio", label: "Portfolio" },
  { value: "order", label: "Order" },
];

export type TcaParams = { from?: string; to?: string; portfolioId?: string | null; group?: TcaGroup };

/** "+12.3 bps"; empty for null. Positive is a cost. */
export const bpsLabel = (bps: number | null | undefined): string => slippageLabel(bps);

/** Cost (positive) is sell-coloured, saving is buy-coloured, nothing or zero has no colour. */
export function bpsTone(bps: number | null | undefined): "cost" | "saving" | null {
  if (bps === null || bps === undefined || !Number.isFinite(bps)) return null;
  const v = bps.toFixed(1);
  if (v === "0.0" || v === "-0.0") return null;
  return bps > 0 ? "cost" : "saving";
}

export const bpsClass = (bps: number | null | undefined): string =>
  ({ cost: "text-sell", saving: "text-buy", none: "" })[bpsTone(bps) ?? "none"];

export function tcaPath(p: TcaParams): string {
  const q = new URLSearchParams();
  if (p.from) q.set("from", p.from);
  if (p.to) q.set("to", p.to);
  if (p.portfolioId) q.set("portfolio_id", p.portfolioId);
  q.set("group", p.group ?? "strategy");
  return `/tca?${q}`;
}

/** What is wrong with the date range, or null. The server allows 1 to 366 days. */
export function tcaRangeProblem(from: string, to: string): string | null {
  if (from === "" || to === "") return "Pick both dates.";
  if (from > to) return "The first day must not be after the last day.";
  if ((Date.parse(to) - Date.parse(from)) / 86_400_000 >= 366) return "The range is at most 366 days.";
  return null;
}

export const csvPath = (p: TcaParams): string => `${tcaPath(p)}&format=csv`;
export const orderTcaPath = (orderId: string): string => `/orders/${orderId}/tca`;

/** Why a summary line has no number. Empty when both numbers are there. */
export function reasonText(row: TcaRow): string {
  const out: string[] = [];
  if (row.arrival_bps == null) out.push("no arrival price on these orders");
  if (row.vwap_bps == null) out.push("not enough volume data for VWAP");
  return out.join("; ");
}

/** "+1.2 bps (3 / 5)", or "—" when nothing was measured. */
export function measuredCell(bps: number | null | undefined, measured: number, orders: number): { text: string; count: string } {
  return { text: bpsLabel(bps) || "—", count: `${measured} / ${orders}` };
}

/** The label of a group. A null strategy key is a portfolio without a strategy. */
export const groupLabel = (g: string | null | undefined): string => g ?? "No strategy";

export type CurrencyGroup = { currency: string; rows: TcaRow[] };

/** Rows per currency (never mixed), currencies and groups sorted, "No strategy" last. */
export function groupRows(rows: TcaRow[]): CurrencyGroup[] {
  const by = new Map<string, TcaRow[]>();
  for (const r of rows) by.set(r.currency, [...(by.get(r.currency) ?? []), r]);
  const rank = (r: TcaRow) => (r.group == null ? 1 : 0);
  return [...by.keys()].sort().map((currency) => ({
    currency,
    rows: by.get(currency)!.slice().sort((a, b) => rank(a) - rank(b) || groupLabel(a.group).localeCompare(groupLabel(b.group))),
  }));
}

/** What the order panel shows: the stored row, or why there is none. */
export type OrderTcaView =
  | { kind: "measured"; tca: OrderTca }
  | { kind: "pending" }
  | { kind: "not_measured"; reason: string };

export function orderTcaView(res: OrderTca | TcaPending): OrderTcaView {
  if ("status" in res) {
    return res.status === "not_measured" ? { kind: "not_measured", reason: res.reason ?? "not measured" } : { kind: "pending" };
  }
  return { kind: "measured", tca: res };
}

/** "Not measured yet" text for a missing benchmark of one order. */
export const benchmarkNote = (reason: string | null | undefined): string => reason ?? "not measured";
