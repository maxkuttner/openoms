import type { ChainQuote } from "./marketStream.ts";

export type ChainState = "live" | "delayed" | "not_subscribed" | "closed" | "waiting" | "refused";
export type ChainStatus = {
  state: ChainState;
  label: string;
  headline: string;
  guidance: string | null;
  tone: "buy" | "warn" | "sell" | "muted";
};

// Input shape: a chain quote that the server may mark as refused.
export type StatusQuote = ChainQuote & { refused?: { code: number | null; message: string } | null };

const CODE_WORDS: Record<number, string> = {
  354: "not subscribed",
  10168: "not subscribed",
  10197: "competing session",
  200: "no such contract",
};

const OPRA_GUIDANCE =
  "Add the OPRA subscription in IBKR Client Portal > Market Data. A paper account must share the market data of the live account.";

export const GUIDANCE = {
  354: OPRA_GUIDANCE,
  10168: OPRA_GUIDANCE,
  10197: "IBKR allows one session for each user. Close the other session that uses this login.",
  200: "IBKR has no such contract. Check the expiry, strike and right.",
  delayed: "Delayed data (about 15 min). Subscribe to OPRA for live prices.",
  closed: "US options trade 09:30 to 16:00 New York time. Prices show the last close.",
  waiting: "Prices come after IBKR opens the lines. On a market holiday prices may not come.",
} as const;

const NY = new Intl.DateTimeFormat("en-US", {
  timeZone: "America/New_York",
  weekday: "short",
  hour: "numeric",
  minute: "numeric",
  hourCycle: "h23",
});

// Weekdays 09:30 up to 16:00 New York time. No holiday table: on a market
// holiday this returns true although the market is shut.
export function usOptionsOpen(now: Date): boolean {
  const p = Object.fromEntries(NY.formatToParts(now).map((x) => [x.type, x.value]));
  if (p.weekday === "Sat" || p.weekday === "Sun") return false;
  const m = Number(p.hour) * 60 + Number(p.minute);
  return m >= 9 * 60 + 30 && m < 16 * 60;
}

const priced = (q: StatusQuote) => q.bid != null || q.ask != null || q.last != null;

function refusedCounts(quotes: StatusQuote[]): [number | null, number][] {
  const n = new Map<number | null, number>();
  for (const q of quotes) if (q.refused) n.set(q.refused.code, (n.get(q.refused.code) ?? 0) + 1);
  return [...n.entries()].sort((a, b) => b[1] - a[1] || (a[0] ?? 0) - (b[0] ?? 0));
}

export function refusedSummary(quotes: StatusQuote[]): string | null {
  const counts = refusedCounts(quotes);
  if (counts.length === 0) return null;
  const total = counts.reduce((s, [, c]) => s + c, 0);
  const parts = counts.map(([code]) => {
    const known = code == null ? undefined : CODE_WORDS[code];
    const msg = quotes.find((q) => q.refused?.code === code)?.refused?.message ?? "";
    return `${code ?? ""} ${known ?? msg.replace(/^IBKR: /, "")}`.trim();
  });
  return `${total} ${total === 1 ? "line" : "lines"} refused: ${parts.join(", ")}`;
}

export function chainStatus(quotes: StatusQuote[], now: Date): ChainStatus {
  const counts = refusedCounts(quotes);
  if (counts.length > 0) {
    const top = counts[0][0];
    const sub = counts.every(([c]) => c === 354 || c === 10168);
    const g = top == null ? null : ((GUIDANCE as Record<number, string>)[top] ?? null);
    return {
      state: sub ? "not_subscribed" : "refused",
      label: sub ? "Not subscribed" : "Refused",
      headline: refusedSummary(quotes) ?? "",
      guidance: g,
      tone: "sell",
    };
  }
  const p = quotes.filter(priced);
  if (p.length > 0 && p.every((q) => q.delayed)) {
    return { state: "delayed", label: "Delayed", headline: "Prices are delayed", guidance: GUIDANCE.delayed, tone: "warn" };
  }
  if (p.length > 0) {
    return { state: "live", label: "Live", headline: "Live prices", guidance: null, tone: "buy" };
  }
  if (!usOptionsOpen(now)) {
    return { state: "closed", label: "Closed", headline: "US options market is closed", guidance: GUIDANCE.closed, tone: "muted" };
  }
  return { state: "waiting", label: "Waiting", headline: "Waiting for prices", guidance: GUIDANCE.waiting, tone: "muted" };
}
