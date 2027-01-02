// Pure helpers for the kill switch: who may use which scope, and the texts.
// The server enforces all of it; this only decides what to offer.

import type { KillScope } from "./api/types.ts";

export const SCOPE_LABEL: Record<KillScope, string> = {
  own: "My own orders and strategies",
  managed: "Portfolios I manage",
  all: "Everything (all users)",
};

/** Scopes the caller may kill: the server decides and sends them with the status. */
export function killScopes(status: { kill_scopes?: KillScope[] } | null | undefined): KillScope[] {
  return status?.kill_scopes ?? [];
}

/** Whether to offer Resume on a halt. A halt set with a wider scope than the caller's widest stays hidden. */
export function mayResumeHalt(scopes: KillScope[], stateScope: string | null): boolean {
  if (scopes.length === 0) return false;
  if (stateScope === "admin") return scopes.includes("all");
  if (stateScope === "pm") return scopes.includes("managed") || scopes.includes("all");
  return true;
}

/** A kill of your own orders cannot flatten: positions belong to portfolios. */
export function flattenAllowed(scope: KillScope): boolean {
  return scope !== "own";
}

export function killSummary(scope: KillScope, flatten: boolean): string {
  const what = scope === "all" ? "all users" : scope === "managed" ? "your managed portfolios" : "your own trading and the strategies you own";
  const base = `Cancel all open orders and halt ${what}. Strategy sessions stay connected.`;
  return flatten ? `${base} Then close all positions with limit orders 5% through the mid, or inside a strategy's price band.` : base;
}

/** A readable text for a failed risk call. Only an `mfa_required` body means a missing 2FA sign-in. */
export function riskErrorText(status: number, message: string, what: "kill" | "resume"): string {
  if (status === 403) {
    if (message.includes("mfa_required")) return "Sign in with 2FA to do this.";
    return what === "resume" ? "You may not resume this halt." : "You may not kill this scope.";
  }
  return `${status}: ${message}`;
}

/** Whether a kill left something to look at. */
export function reportHasFailures(r: { cancel_failures: string[]; flatten_failures: string[] }): boolean {
  return r.cancel_failures.length + r.flatten_failures.length > 0;
}
