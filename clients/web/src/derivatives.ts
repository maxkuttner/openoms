// Pure helpers for the Trade screen's Options (and Futures) tabs: which tabs an
// instrument gets, the words for a listing's state, the at-the-money strike and
// the strikes worth live quotes. Free of React and the API client so `node --test`
// can load it.

/** One market that lists options or futures on an instrument (GET /instruments/{id}/derivatives). */
export type DerivativesEntry = {
  kind: "options" | "futures";
  /** The market's venue code, e.g. OPRA. */
  venue: string;
  market_label: string;
  /** The product contracts come from; null when there is none. */
  relay: { product: string; label: string } | null;
  /** `not_loaded`: never loaded; the tab starts the load (POST .../load) when it opens. */
  status: "ready" | "not_loaded" | "loading" | "not_listed" | "no_source" | "failed";
  error: string | null;
  /** YYYY-MM-DD, ascending. */
  expiries: string[];
  /** OCC roots (e.g. SPX, SPXW); empty for futures and non-OCC markets. */
  roots: string[];
  quotes_available: boolean;
};

export type ChainLeg = { instrument_id: number; symbol: string };
/** One strike of an options chain (GET /instruments/{id}/options); a side never listed is null. */
export type OptionChainRow = { strike: number; call: ChainLeg | null; put: ChainLeg | null };

export type MarketTab = "chart" | "options" | "futures";

/** Chart always; Options and Futures when at least one market lists that kind on the instrument. */
export function tabsFor(entries: DerivativesEntry[]): MarketTab[] {
  const tabs: MarketTab[] = ["chart"];
  if (entries.some((e) => e.kind === "options")) tabs.push("options");
  if (entries.some((e) => e.kind === "futures")) tabs.push("futures");
  return tabs;
}

/** The notice a listing needs, or null when its grid speaks for itself. */
export function statusCopy(entry: DerivativesEntry, symbol: string): string | null {
  const market = entry.market_label;
  switch (entry.status) {
    case "not_loaded": // the tab starts the load as it opens
    case "loading":
      return `Loading contracts from ${market}…`;
    case "no_source":
      return `No contract source for ${market}: set up a source`;
    case "failed":
      return `Could not load contracts from ${market}: ${entry.error ?? "unknown error"}`;
    case "not_listed":
      return `No ${entry.kind} available for ${symbol}`;
    case "ready":
      // every stored contract may have expired since the last load
      if (entry.expiries.length === 0) return `No ${entry.kind} available for ${symbol}`;
      if (!entry.quotes_available) return `No quotes for ${market}: set up a source`;
      return null;
  }
}

/** The tab's own load request: its error when refused, and whether it was answered at all. */
export type LoadRequest = { error: string | null; answered: boolean };

/**
 * The listing as the tab shows it, given its own load request. A refused request reads
 * as failed with that error. An accepted one whose listing still (or again) reads
 * `not_loaded` stored nothing (its source went away meanwhile), so it reads as failed
 * too. Either way the notice offers Retry instead of "Loading…" forever.
 */
export function shownListing(entry: DerivativesEntry, load: LoadRequest): DerivativesEntry {
  if (load.error !== null) return { ...entry, status: "failed", error: load.error };
  if (load.answered && entry.status === "not_loaded") {
    return { ...entry, status: "failed", error: "the load ended without contracts; try again" };
  }
  return entry;
}

/** True when the notice is about a missing source, so it should link to Data feeds. */
export const needsSource = (entry: DerivativesEntry): boolean =>
  entry.status === "no_source" || (entry.status === "ready" && entry.expiries.length > 0 && !entry.quotes_available);

/** Market first, relay second: "OPRA — via IBKR · Delayed", or "Deribit — direct" when the market relays itself. */
export function relayLine(entry: DerivativesEntry, delayed: boolean): string {
  const market = entry.market_label;
  let line = market;
  if (entry.relay) line = entry.relay.label === market ? `${market} — direct` : `${market} — via ${entry.relay.label}`;
  return delayed ? `${line} · Delayed` : line;
}

/** Index of the strike nearest the underlying's price; null without a price or strikes. */
export function atmIndex(strikes: number[], underlyingPrice: number | null): number | null {
  if (underlyingPrice === null || strikes.length === 0) return null;
  let best = 0;
  for (let i = 1; i < strikes.length; i++) {
    if (Math.abs(strikes[i] - underlyingPrice) < Math.abs(strikes[best] - underlyingPrice)) best = i;
  }
  return best;
}

/**
 * The contract ids that get live quotes: calls and puts of the rows within `around`
 * strikes of the money (cut off at the chain's ends). Without an ATM row (no price
 * yet) the middle of the chain stands in.
 */
export function visibleIds(chain: OptionChainRow[], atm: number | null, around: number): number[] {
  if (chain.length === 0) return [];
  const centre = atm ?? Math.floor(chain.length / 2);
  const rows = chain.slice(Math.max(0, centre - around), centre + around + 1);
  const ids: number[] = [];
  for (const row of rows) {
    if (row.call) ids.push(row.call.instrument_id);
    if (row.put) ids.push(row.put.instrument_id);
  }
  return ids;
}

// OCC symbology: root, then YYMMDD, C/P and the strike in 8 digits (15 characters after the root).
const OCC = /^([A-Z0-9]+)\d{6}[CP]\d{8}$/;

/** The OCC root the chain's contracts carry (the server picks one when none is asked for). */
export function chainRoot(chain: OptionChainRow[]): string | null {
  const leg = chain.find((r) => r.call || r.put);
  const symbol = leg?.call?.symbol ?? leg?.put?.symbol;
  return symbol?.match(OCC)?.[1] ?? null;
}

/** Every contract id in the chain, calls and puts. */
export function chainIds(chain: OptionChainRow[]): number[] {
  return chain.flatMap((r) => [r.call?.instrument_id, r.put?.instrument_id]).filter((id): id is number => id !== undefined);
}

/** `items` split into runs of at most `size` (keeps each /marks URL short). */
export function chunks<T>(items: T[], size: number): T[][] {
  const out: T[][] = [];
  for (let i = 0; i < items.length; i += size) out.push(items.slice(i, i + size));
  return out;
}

/** The fields of a /marks row the chain shows. */
export type MarkPrices = { bid: number | null; ask: number | null; price: number | null; step: "mid" | "last" | "close" | null };

/** A contract's mark as grid prices, for strikes outside the live window: a mid is no trade, so not a "last". */
export function quoteFromMark(mark: MarkPrices): { bid: number | null; ask: number | null; last: number | null } {
  return { bid: mark.bid, ask: mark.ask, last: mark.step === "mid" ? null : mark.price };
}

/** What a contract shows: its live quote, else its last mark; `live` says which (only a
 *  live price may go on the ticket: a mark can be hours old). */
export type ShownQuote = { bid: number | null; ask: number | null; last: number | null; live: boolean };

export function shownQuote(
  live: { bid: number | null; ask: number | null; last: number | null } | undefined,
  mark: MarkPrices | undefined,
): ShownQuote | undefined {
  if (live) return { bid: live.bid, ask: live.ask, last: live.last, live: true };
  return mark ? { ...quoteFromMark(mark), live: false } : undefined;
}

/** A strategy's net price: positive a debit, negative a credit; null when any leg has no
 *  price yet (a missing price is not zero). */
export function strategyNet(legs: { side: "buy" | "sell"; referencePrice: number | null; quantity?: number }[]): number | null {
  if (legs.length === 0 || legs.some((l) => l.referencePrice === null)) return null;
  return legs.reduce((sum, l) => sum + (l.referencePrice ?? 0) * (l.side === "buy" ? 1 : -1) * (l.quantity ?? 1), 0);
}

/** A call is in the money below the underlying's price, a put above it. */
export function isInTheMoney(side: "call" | "put", strike: number, underlyingPrice: number | null): boolean {
  if (underlyingPrice === null) return false;
  return side === "call" ? strike < underlyingPrice : strike > underlyingPrice;
}
