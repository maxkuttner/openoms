// Pure helpers for the kill switch: who may use which scope, and the texts.
// The server enforces all of it; this only decides what to offer.

import type { Me } from "./access.ts";
import type { KillScope } from "./api/types.ts";

export const SCOPE_LABEL: Record<KillScope, string> = {
  own: "My own orders and strategies",
  managed: "Portfolios I manage",
  all: "Everything (all users)",
};

/** Scopes the session may kill: admin all, pm own and managed, trader own, viewer none. */
export function killScopes(me: Pick<Me, "role" | "portfolios"> | null | undefined): KillScope[] {
  if (!me) return [];
  if (me.role === "admin") return ["own", "managed", "all"];
  const list = me.portfolios ?? [];
  // can_allocate marks a pm; can_trade marks a role that may place orders.
  if (list.some((p) => p.can_allocate)) return ["own", "managed"];
  if (list.some((p) => p.can_trade)) return ["own"];
  return [];
}

/** A kill of your own orders cannot flatten: positions belong to portfolios. */
export function flattenAllowed(scope: KillScope): boolean {
  return scope !== "own";
}

export function killSummary(scope: KillScope, flatten: boolean): string {
  const what = scope === "all" ? "all users" : scope === "managed" ? "your managed portfolios" : "your own trading";
  const base = `Cancel all open orders and halt ${what}. Strategy sessions stay connected.`;
  return flatten ? `${base} Then close all positions with market orders.` : base;
}

/** A readable text for a failed risk call. 403 usually means the 2FA step is missing. */
export function riskErrorText(status: number, message: string): string {
  if (status === 403) {
    return message.includes("mfa_required")
      ? "Sign in with 2FA to do this."
      : "You are not allowed to do this. Flatten and resume need a 2FA sign-in.";
  }
  return `${status}: ${message}`;
}

/** Whether a kill left something to look at. */
export function reportHasFailures(r: { cancel_failures: string[]; flatten_failures: string[] }): boolean {
  return r.cancel_failures.length + r.flatten_failures.length > 0;
}
