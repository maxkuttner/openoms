// What the Options and Futures tabs share: the markets an instrument has, starting a
// market's contract load when its tab opens, the notice for a listing's state, the
// market switch, and the contract a click puts on the ticket.
import { useEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { api } from "../../api/client";
import { needsSource, statusCopy, withLoadError, type DerivativesEntry } from "../../derivatives";
import type { Side } from "../trading/types";

/** How often to ask again while a market's contracts are still loading. */
const LOADING_POLL_MS = 2000;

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
 * Returns the entry as the tab should show it: a refused load request reads as failed
 * with that error, instead of "Loading…" forever.
 */
export function useListingLoad(instrumentId: number, entry: DerivativesEntry): { shown: DerivativesEntry; retry: () => void } {
  const qc = useQueryClient();
  const [loadError, setLoadError] = useState<string | null>(null);
  const startLoad = () => {
    setLoadError(null);
    api.post(`/instruments/${instrumentId}/derivatives/${encodeURIComponent(entry.venue)}/${entry.kind}/load`, {})
      .then(() => qc.invalidateQueries({ queryKey: ["/instruments", instrumentId, "derivatives"] }))
      .catch((err) => setLoadError(err instanceof Error ? err.message : String(err)));
  };
  const loadAsked = useRef(false);
  useEffect(() => {
    if (entry.status !== "not_loaded" || loadAsked.current) return;
    loadAsked.current = true;
    startLoad();
  }, [entry.status]); // eslint-disable-line react-hooks/exhaustive-deps
  return { shown: withLoadError(entry, loadError), retry: startLoad };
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
