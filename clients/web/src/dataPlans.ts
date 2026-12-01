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
