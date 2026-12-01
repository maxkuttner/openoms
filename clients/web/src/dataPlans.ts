// Pure helpers for a connection's data plan (drawer section and Data feeds Details).

import { age } from "./venueSources.ts";

const SOURCE_WORD: Record<string, string> = {
  detected: "detected",
  observed: "observed",
  manual: "set manually",
};

/** "Algo Trader Plus · detected 2 min ago". */
export function planLine(p: { label: string; source: string; checked_at: string }, now: Date): string {
  const word = SOURCE_WORD[p.source] ?? p.source;
  return `${p.label} · ${word} ${age(now.getTime() - new Date(p.checked_at).getTime())} ago`;
}

import type { DataPlanView } from "./api/types.ts";

/** The level in words, as the board shows it. */
export function levelWords(level: string): string {
  return { realtime: "real-time", delayed: "delayed", other_market: "other market", none: "not subscribed" }[level] ?? level;
}

/** How the drawer shows a connection's plan: not at all, evidence only, or with a picker. */
export function dataPlanMode(v: DataPlanView): "hidden" | "read-only" | "editable" {
  if (v.plans.length > 0 || v.can_detect) return "editable";
  return v.resolved.length > 0 ? "read-only" : "hidden";
}
