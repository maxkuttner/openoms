// Approvals queue: the held-order shape, the visibility rules and the request
// bodies, kept apart from the page so they can be tested without React.

import { TERMINAL } from "./orders.ts";

/** One row of GET /approvals (PendingOrder in docs/openapi.json). */
export type PendingOrder = {
  order_id: string;
  portfolio_id: string;
  instrument_id: string;
  instrument_symbol: string;
  side: string;
  quantity: number;
  notional?: number | null;
  reason: string;
  submitted_by: string;
  submitted_by_id: string;
  requested_at: string;
  expires_at?: string | null;
};

/** The submitter never approves their own order. The server enforces it too. */
export function canApprove(row: PendingOrder, me: { principal_id: string }): boolean {
  return row.submitted_by_id !== me.principal_id;
}

/** An order is open until it reaches a final state. A held order is open. */
export function isOpen(status: string): boolean {
  return !TERMINAL.has(status);
}

/** Time left before a held order times out, as short text. */
export function expiresIn(row: Pick<PendingOrder, "expires_at">, now: Date): string {
  if (!row.expires_at) return "no expiry";
  const ms = Date.parse(row.expires_at) - now.getTime();
  if (Number.isNaN(ms)) return "no expiry";
  if (ms <= 0) return "expired";
  const minutes = Math.floor(ms / 60_000);
  if (minutes < 1) return "under 1 min";
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} h ${minutes % 60} min`;
  return `${Math.floor(hours / 24)} d ${hours % 24} h`;
}

/** Approve and reject paths. The order id is a UUID, so it needs no escaping. */
export const approvePath = (orderId: string) => `/approvals/${orderId}/approve`;
export const rejectPath = (orderId: string) => `/approvals/${orderId}/reject`;

/** The reject body, or null while the reason is empty. */
export function rejectBody(reason: string): { reason: string } | null {
  const r = reason.trim();
  return r === "" ? null : { reason: r };
}

/** Plain text for an approve result (ApprovalOutcome). */
export function outcomeText(o: { outcome: string; detail?: unknown }): string {
  switch (o.outcome) {
    case "routed": return "Approved and sent to the venue";
    case "algo_started": return "Approved. The OMS sends the child orders over the window";
    case "armed": return "Approved. The OMS holds the stop until it triggers";
    case "blocked": {
      const reason = (o.detail as { reason?: string } | undefined)?.reason;
      return `Refused at approval${reason ? `: ${reason}` : ""}. The order is canceled`;
    }
    case "unsettled": return "Sent, but the venue gave no clear answer. Recon will settle it";
    case "not_pending": return "No longer waiting";
    default: return "Done";
  }
}
