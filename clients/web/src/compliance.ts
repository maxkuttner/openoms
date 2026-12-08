// Compliance admin screens: the checks and the request bodies, kept apart
// from the components so they can be tested without React.

export type RestrictedMode = "BLOCK" | "ALLOW_GROUPS";

export type RestrictedInstrument = {
  instrument_id: number;
  symbol?: string;
  name?: string;
  mode: RestrictedMode;
  group_ids: string[];
  reason: string | null;
};

export type Rule = { kind: string; value?: string | null };
export type Approval = { threshold_notional: number; expires_after_minutes?: number | null };

export type PortfolioCompliance = {
  portfolio_id: string;
  base_currency: string | null;
  rules: Rule[];
  approval: Approval | null;
};

export const INSTRUMENT_CLASSES = ["SPOT", "FUTURE", "FORWARD", "OPTION", "SWAP", "PERPETUAL", "CFD", "BOND", "WARRANT"];
export const ASSET_CLASSES = ["EQUITY", "FX", "COMMODITY", "DEBT", "INDEX", "CRYPTO", "ALTERNATIVE"];
export const MAX_EXPIRY_MINUTES = 10080;
export const DEFAULT_EXPIRY_MINUTES = 1440;

export function validateRestriction(r: RestrictedInstrument): string | null {
  if (r.mode === "ALLOW_GROUPS" && r.group_ids.length === 0) return "Pick at least one group, or block the instrument for everyone.";
  return null;
}

export function validateApproval(a: { threshold_notional: number; expires_after_minutes: number }): string | null {
  if (!Number.isFinite(a.threshold_notional) || a.threshold_notional <= 0) return "The threshold must be more than zero.";
  const m = a.expires_after_minutes;
  if (!Number.isInteger(m) || m < 1 || m > MAX_EXPIRY_MINUTES) return `Expiry must be a whole number of minutes, 1 to ${MAX_EXPIRY_MINUTES}.`;
  return null;
}

const INSTRUMENT_WORDS: Record<string, string> = {
  SPOT: "spot", FUTURE: "futures", FORWARD: "forwards", OPTION: "options", SWAP: "swaps",
  PERPETUAL: "perpetuals", CFD: "CFDs", BOND: "bonds", WARRANT: "warrants",
};

export function ruleLabel(rule: { kind: string; value?: string | null }): string {
  const v = rule.value ?? "";
  if (rule.kind === "LONG_ONLY") return "Long only";
  if (rule.kind === "NO_INSTRUMENT_CLASS") return `No ${INSTRUMENT_WORDS[v] ?? v}`;
  if (rule.kind === "NO_ASSET_CLASS") return `No ${v}`;
  return rule.kind;
}

export function instrumentLabel(r: { instrument_id: number; symbol?: string; name?: string }): string {
  return r.symbol ? `${r.symbol} · ${r.name ?? ""}`.replace(/ · $/, "") : `Instrument ${r.instrument_id}`;
}

export function restrictionSummary(r: RestrictedInstrument, groups: { id: string; name: string }[]): string {
  if (r.mode === "BLOCK") return "Blocked for everyone";
  const names = r.group_ids.map((id) => groups.find((g) => g.id === id)?.name ?? id);
  return `Only ${names.join(", ")}`;
}

/** Body for PUT /admin/restricted-instruments/{id}. A blank reason is null. */
export function restrictedBody(r: RestrictedInstrument) {
  return {
    mode: r.mode,
    group_ids: r.mode === "ALLOW_GROUPS" ? [...new Set(r.group_ids)] : [],
    reason: r.reason?.trim() ? r.reason.trim() : null,
  };
}

/** Whether saving would change anything. */
export function restrictedChanged(before: RestrictedInstrument, after: RestrictedInstrument): boolean {
  const a = restrictedBody(before);
  const b = restrictedBody(after);
  return a.mode !== b.mode || a.reason !== b.reason || [...a.group_ids].sort().join() !== [...b.group_ids].sort().join();
}

const ruleKey = (r: Rule) => `${r.kind}:${r.value ?? ""}`;

export const KNOWN_KINDS = ["NO_INSTRUMENT_CLASS", "NO_ASSET_CLASS", "LONG_ONLY"];

/** Rules this screen has no checkbox for (shown read-only, removable). */
export function unknownRules(rules: Rule[]): Rule[] {
  return rules.filter((r) => !KNOWN_KINDS.includes(r.kind) ||
    (r.kind === "NO_INSTRUMENT_CLASS" && !INSTRUMENT_CLASSES.includes(r.value ?? "")) ||
    (r.kind === "NO_ASSET_CLASS" && !ASSET_CLASSES.includes(r.value ?? "")));
}

/** Whether the server settings differ from the snapshot the form was loaded from. */
export function isStale(loaded: PortfolioCompliance, fresh: PortfolioCompliance): boolean {
  return portfolioChanged(loaded, portfolioForm(fresh));
}

export const STALE_MESSAGE = "Changed by someone else — reload";

export function hasRule(rules: Rule[], rule: Rule): boolean {
  return rules.some((r) => ruleKey(r) === ruleKey(rule));
}

export function toggleRule(rules: Rule[], rule: Rule, on: boolean): Rule[] {
  const rest = rules.filter((r) => ruleKey(r) !== ruleKey(rule));
  return on ? [...rest, rule] : rest;
}

export type PortfolioForm = {
  rules: Rule[];
  approval_on: boolean;
  threshold_notional: number;
  expires_after_minutes: number;
};

export function portfolioForm(p: PortfolioCompliance): PortfolioForm {
  return {
    rules: p.rules,
    approval_on: p.approval !== null,
    threshold_notional: p.approval?.threshold_notional ?? 0,
    expires_after_minutes: p.approval?.expires_after_minutes ?? DEFAULT_EXPIRY_MINUTES,
  };
}

/** Body for PUT /admin/portfolios/{id}/compliance. The whole set goes out; approval null removes the threshold. */
export function portfolioBody(f: PortfolioForm) {
  return {
    rules: f.rules.map((r) => (r.kind === "LONG_ONLY" ? { kind: r.kind } : { kind: r.kind, value: r.value })),
    approval: f.approval_on
      ? { threshold_notional: f.threshold_notional, expires_after_minutes: f.expires_after_minutes }
      : null,
  };
}

/** Whether saving would change anything. A removed threshold counts as a change only if one was set. */
export function portfolioChanged(before: PortfolioCompliance, f: PortfolioForm): boolean {
  const a = portfolioBody(portfolioForm(before));
  const b = portfolioBody(f);
  const keys = (x: { rules: { kind: string; value?: string | null }[] }) => x.rules.map(ruleKey).sort().join("|");
  if (keys(a) !== keys(b)) return true;
  if ((a.approval === null) !== (b.approval === null)) return true;
  return a.approval !== null && (
    a.approval.threshold_notional !== b.approval!.threshold_notional ||
    a.approval.expires_after_minutes !== b.approval!.expires_after_minutes
  );
}

/** Text for an API error. Server messages are plain text; 422 means a setup problem. */
export function complianceError(status: number, message: string): string {
  if (status === 422 && /base currency/i.test(message)) return "Set a base currency on this portfolio first (Admin, Trading, Portfolios).";
  return status === 400 || status === 422 ? message : `${status}: ${message}`;
}
