// What the Options and Futures tabs share: the markets an instrument has, starting a
// market's contract load when its tab opens, the notice for a listing's state, the
// market switch, the contracts' last marks, their bid/ask buttons, and the contract a
// click puts on the ticket.
import { useEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { api } from "../../api/client";
import { chunks, needsSource, shownListing, statusCopy, type DerivativesEntry, type LoadRequest, type MarkPrices } from "../../derivatives";
import type { Side } from "../trading/types";

/** How often to ask again while a market's contracts are still loading. */
const LOADING_POLL_MS = 2000;
/** Contract ids per /marks request (keeps the URL short on long chains). */
const MARKS_PER_REQUEST = 150;

/** A price with two decimals; "—" when there is none. */
export const fmt = (n: number | null | undefined) =>
  n === null || n === undefined ? "—" : n.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });

/** A contract the trader clicked, for the order ticket: buy at the ask, sell at the bid.
 *  No side: the ticket keeps its own. No price: the ticket keeps its order type and limit. */
export type ContractPick = { id: string; symbol: string; venue: string; name: string; side?: Side; price?: number; fromChain: true };

/** The markets listing options or futures on an instrument; polled while any of them is loading. */
export function useDerivatives(instrumentId: number | null) {
  return useQuery<DerivativesEntry[]>({
    queryKey: ["/instruments", instrumentId, "derivatives"],
    queryFn: () => api.get<DerivativesEntry[]>(`/instruments/${instrumentId}/derivatives`),
    enabled: instrumentId !== null,
    refetchInterval: (q) => (q.state.data?.some((e) => e.status === "loading") ? LOADING_POLL_MS : false),
  });
}

/**
 * Contracts load when a tab opens, not on the header pick: a listing never loaded is
 * started once here (the caller is keyed per instrument and market); `retry` asks again.
 * Returns the entry as the tab should show it (see `shownListing`): a refused load, or
 * one that left the listing not loaded, reads as failed instead of "Loading…" forever.
 */
export function useListingLoad(instrumentId: number, entry: DerivativesEntry): { shown: DerivativesEntry; retry: () => void } {
  const qc = useQueryClient();
  const [request, setRequest] = useState<LoadRequest>({ error: null, answered: false });
  const startLoad = () => {
    setRequest({ error: null, answered: false });
    api.post(`/instruments/${instrumentId}/derivatives/${encodeURIComponent(entry.venue)}/${entry.kind}/load`, {})
      // answered once the listing has been read again, so a stale not_loaded never counts
      .then(() => qc.invalidateQueries({ queryKey: ["/instruments", instrumentId, "derivatives"] }))
      .then(() => setRequest({ error: null, answered: true }))
      .catch((err) => setRequest({ error: err instanceof Error ? err.message : String(err), answered: true }));
  };
  const loadAsked = useRef(false);
  useEffect(() => {
    if (entry.status !== "not_loaded" || loadAsked.current) return;
    loadAsked.current = true;
    startLoad();
  }, [entry.status]); // eslint-disable-line react-hooks/exhaustive-deps
  return { shown: shownListing(entry, request), retry: startLoad };
}

/**
 * The last marks of `ids`, by id: what a contract shows until (or without) a live quote.
 * Fetched in batches and keyed on the full id list. `refreshMs`: fetch again this often;
 * without it, once per id list.
 */
export function useMarks(ids: number[], refreshMs?: number) {
  return useQuery<Record<number, MarkPrices>>({
    queryKey: ["/marks", "contracts", ids.join(",")],
    queryFn: async () => {
      const pages = await Promise.all(chunks(ids, MARKS_PER_REQUEST).map((batch) =>
        api.get<(MarkPrices & { instrument_id: number })[]>(`/marks?instrument_ids=${batch.join(",")}`)));
      const byId: Record<number, MarkPrices> = {};
      for (const m of pages.flat()) byId[m.instrument_id] = m;
      return byId;
    },
    enabled: ids.length > 0,
    ...(refreshMs ? { refetchInterval: refreshMs } : { staleTime: Infinity }),
  });
}

/**
 * A bid or ask to click: the ask buys, the bid sells. Coloured when the price is live;
 * grey when it is only a mark (then no price goes on the ticket). No `symbol`: there is
 * no contract on this side, and the button is disabled.
 */
export function PriceButton({ field, price, live, symbol, picked = false, onClick }: {
  field: "bid" | "ask";
  price: number | null | undefined;
  live: boolean;
  symbol: string | null;
  /** Highlighted as a chosen strategy leg. */
  picked?: boolean;
  onClick: () => void;
}) {
  const buy = field === "ask";
  return (
    <Button variant="ghost" size="sm" disabled={symbol === null} onClick={onClick}
      aria-label={symbol === null ? undefined : `${buy ? "Buy" : "Sell"} ${symbol}${live ? ` at the ${field}` : ""}`}
      className={cn("num h-6 w-full justify-end rounded-none px-2 text-xs font-normal",
        live ? (buy ? "text-buy" : "text-sell") : "text-muted-foreground",
        picked && (buy ? "bg-buy/15" : "bg-sell/15"))}>
      {fmt(price)}
    </Button>
  );
}

/** The notice for a listing that has no grid to show (or no quotes for it), with what to do about it. */
export function ListingNotice({ symbol, entry, retry }: { symbol: string; entry: DerivativesEntry; retry: () => void }) {
  const text = statusCopy(entry, symbol);
  if (!text) return null;
  const warn = entry.status === "failed" || needsSource(entry);
  return (
    <p className={cn("rounded-md border px-3 py-2 text-sm", warn ? "border-warn text-warn" : "text-muted-foreground")}>
      {text}
      {needsSource(entry) && <> · <Link to="/admin/data-feeds" className="underline">Data feeds</Link></>}
      {entry.status === "failed" && <Button variant="link" size="sm" className="h-auto px-1.5" onClick={retry}>Retry</Button>}
    </p>
  );
}

/** One button per market when several list the kind; nothing when there is one. */
export function MarketSwitch({ markets, venue, onChange }: { markets: DerivativesEntry[]; venue: string; onChange: (venue: string) => void }) {
  if (markets.length < 2) return null;
  return (
    <ToggleGroup type="single" variant="outline" size="sm" value={venue} onValueChange={(v) => v && onChange(v)} aria-label="Market">
      {markets.map((m) => <ToggleGroupItem key={m.venue} value={m.venue}>{m.market_label}</ToggleGroupItem>)}
    </ToggleGroup>
  );
}
