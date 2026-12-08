// Block orders: the allocation plan the ticket sends, its checks and preview,
// and the shapes and rows of the allocation report. No React, so node --test loads it.

import { formatFees, type FeeAmount } from "./fees.ts";
import { splitQty } from "./components/trading/splitQty.ts";

export type AllocationMode = "fixed" | "percent" | "weight";
export type PlanLeg = { portfolio_id: string; weight: number; residual?: boolean };
export type AllocationPlanValue = { mode: AllocationMode; legs: PlanLeg[] };

export const MODE_LABEL: Record<AllocationMode, string> = {
  fixed: "Fixed quantities",
  percent: "Percent",
  weight: "Weights",
};

const SCALE = 1e8;
const MAX_ABS = 1e12;
const units = (q: number) => BigInt(Math.round(q * SCALE));
const fromUnits = (u: bigint) => Number(u) / SCALE;

/** A number without float noise: at most 8 decimals, no trailing zeros. */
export const fmtNum = (n: number) => String(Number(n.toFixed(8)));

type Named = (portfolioId: string) => string;
const idName: Named = (id) => id;

/** What a user must fix before the plan can be sent, or null. Mirrors validate_plan on the server. */
export function planProblem(plan: AllocationPlanValue, quantity: number, nameOf: Named = idName): string | null {
  const { legs, mode } = plan;
  if (legs.length === 0) return "Add at least one portfolio.";
  if (legs.some((l) => !l.portfolio_id)) return "Pick a portfolio for every leg.";
  const seen = new Set<string>();
  for (const l of legs) {
    if (seen.has(l.portfolio_id)) return `${nameOf(l.portfolio_id)} is in the plan twice.`;
    seen.add(l.portfolio_id);
  }
  for (const l of legs) {
    if (!Number.isFinite(l.weight) || l.weight > MAX_ABS) return `${nameOf(l.portfolio_id)}: the number is too large.`;
    if (units(l.weight) <= 0n) return `${nameOf(l.portfolio_id)}: the amount must be above zero.`;
  }
  if (legs.filter((l) => l.residual).length > 1) return "Only one leg can take the rest.";
  if (mode === "weight") return null;
  if (mode === "fixed" && !(quantity > 0)) return "Enter the order quantity first.";
  const want = mode === "fixed" ? quantity : 100;
  const got = legs.reduce((a, l) => a + units(l.weight), 0n);
  // Same tolerance as the server: 1 unit for fixed, 1e-6 per leg for percent.
  const tol = mode === "percent" ? BigInt(100 * legs.length) : 1n;
  const diff = got - units(want);
  if ((diff < 0n ? -diff : diff) > tol) {
    return `The ${mode === "fixed" ? "quantities" : "percentages"} add up to ${fmtNum(fromUnits(got))}, but must add up to ${fmtNum(want)}.`;
  }
  return null;
}

/** The sum the legs must reach, and the sum they have. */
export function planSum(plan: AllocationPlanValue, quantity: number): { want: number | null; got: number } {
  const got = fromUnits(plan.legs.reduce((a, l) => a + (Number.isFinite(l.weight) ? units(l.weight) : 0n), 0n));
  return { want: plan.mode === "fixed" ? (quantity > 0 ? quantity : null) : plan.mode === "percent" ? 100 : null, got };
}

/** The index of the leg that takes the rounding rest: the marked leg, else the first. */
export const residualIndex = (legs: PlanLeg[]) => Math.max(0, legs.findIndex((l) => l.residual));

/**
 * The planned share of each leg of the ordered quantity, or null for an invalid plan.
 * It splits with no lot size (the ticket does not know it), so it is an estimate:
 * the server splits the filled quantity in whole lots.
 */
export function planShares(plan: AllocationPlanValue, quantity: number): number[] | null {
  if (planProblem(plan, quantity) !== null || !(quantity > 0)) return null;
  return splitQty(quantity, null, plan.legs.map((l, i) => ({ weight: l.weight, residual: i === residualIndex(plan.legs) })));
}

/** The `allocation` field of POST /orders/submit. */
export function allocationBody(plan: AllocationPlanValue) {
  return {
    mode: plan.mode,
    legs: plan.legs.map((l) => ({ portfolio_id: l.portfolio_id, weight: l.weight, ...(l.residual ? { residual: true } : {}) })),
  };
}

/** A block needs can_allocate on the chosen portfolio, and a plain market or limit order. */
export function allocateOffered(
  portfolio: { can_allocate: boolean } | undefined,
  orderType: string,
  advanced: { takeProfit: string; oco: boolean },
): boolean {
  if (!portfolio?.can_allocate) return false;
  if (orderType !== "market" && orderType !== "limit") return false;
  return !advanced.takeProfit && !advanced.oco;
}

/** Portfolios that can be a child: tradeable, active, and not the block's own portfolio. */
export function childChoices<P extends { portfolio_id: string; can_trade: boolean; status: string }>(portfolios: P[], stagingId: string | null): P[] {
  return portfolios.filter((p) => p.can_trade && p.status === "ACTIVE" && p.portfolio_id !== stagingId);
}

/** Plain text for a refused block. The server message already names the child. */
export function refusalText(message: string): string {
  if (message.includes("child_needs_approval")) {
    return `A child portfolio would need approval, so the block is refused. ${message}`;
  }
  if (message.includes("block_needs_approval")) {
    return `The block portfolio would need approval, and a block is never held. ${message}`;
  }
  return message;
}

// Report shapes: Report, ReportLeg, BlockSummary and Allocation in docs/openapi.json.
export type ReportLeg = {
  portfolio_id: string;
  portfolio_code: string;
  weight: number;
  qty: number;
  price: number;
  notional: number;
  fees: FeeAmount[];
};
export type Report = {
  order_id: string;
  symbol: string;
  side: string;
  mode: string;
  status: string;
  reason?: string | null;
  filled_qty: number;
  avg_px?: number | null;
  legs: ReportLeg[];
  unsplit_fees: FeeAmount[];
};
export type BlockSummary = {
  order_id: string;
  symbol: string;
  side: string;
  status: string;
  filled_qty: number;
  avg_px?: number | null;
  children: number;
};
export type Allocation = {
  id: string;
  order_id: string;
  from_portfolio_id: string;
  to_portfolio_id: string;
  instrument_id: string;
  qty: number;
  price: number;
  created_at: string;
};

export const BLOCKS_PATH = "/allocations?limit=500";
export const reportPath = (orderId: string) => `/orders/${orderId}/allocation-report`;
export const csvPath = (orderId: string) => `${reportPath(orderId)}?format=csv`;
export const allocationsPath = (orderId: string) => `/orders/${orderId}/allocations`;
/** The report page, opened on one block. */
export const reportHref = (orderId: string) => `/allocations?order=${orderId}`;

/** "3 portfolios" or "1 portfolio". */
export const portfoliosText = (n: number) => `${n} ${n === 1 ? "portfolio" : "portfolios"}`;

/** How many viewable portfolios each block has, by order id. */
export function blockChildren(blocks: BlockSummary[]): Map<string, number> {
  return new Map(blocks.map((b) => [b.order_id, b.children]));
}

export function statusText(status: string): string {
  switch (status) {
    case "pending": return "Waiting for the block to finish";
    case "done": return "Allocated";
    case "failed": return "Failed";
    case "none": return "No plan (manual allocation)";
    default: return status;
  }
}

export function plannedText(mode: string, weight: number): string {
  if (!(weight > 0)) return "—";
  return mode === "percent" ? `${fmtNum(weight)} %` : fmtNum(weight);
}

export type ReportRow = { key: string; label: string; planned: string; qty: string; price: string; notional: string; fees: string; total: boolean };

/** One row per leg and a total row. Quantities are summed in 1e-8 units, so the total is exact. */
export function reportRows(r: Report): ReportRow[] {
  const rows: ReportRow[] = r.legs.map((l) => ({
    key: l.portfolio_id,
    label: l.portfolio_code,
    planned: plannedText(r.mode, l.weight),
    qty: fmtNum(l.qty),
    price: l.qty > 0 ? fmtNum(l.price) : "—",
    notional: l.qty > 0 ? fmtNum(l.notional) : "—",
    fees: formatFees(l.fees) || "—",
    total: false,
  }));
  const qty = fromUnits(r.legs.reduce((a, l) => a + units(l.qty), 0n));
  const notional = fromUnits(r.legs.reduce((a, l) => a + units(l.notional), 0n));
  const fees = new Map<string, bigint>();
  for (const f of r.legs.flatMap((l) => l.fees)) fees.set(f.currency, (fees.get(f.currency) ?? 0n) + units(f.amount));
  rows.push({
    key: "total",
    label: "Total",
    planned: r.mode === "manual" ? "—" : plannedText(r.mode, fromUnits(r.legs.reduce((a, l) => a + units(l.weight), 0n))),
    qty: fmtNum(qty),
    price: r.avg_px != null ? fmtNum(r.avg_px) : "—",
    notional: fmtNum(notional),
    fees: formatFees([...fees].map(([currency, u]) => ({ currency, amount: fromUnits(u) }))) || "—",
    total: true,
  });
  return rows;
}
