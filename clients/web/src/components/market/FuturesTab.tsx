import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { api } from "../../api/client";
import { relayLine, shownQuote, type DerivativesEntry } from "../../derivatives";
import { basisVsFrontMonth, frontMonth, openContracts, venueToday, type ListedFuture } from "../../futures";
import { MAX_WATCH } from "../../marketStream";
import type { Side } from "../trading/types";
import { fmt, ListingNotice, MarketSwitch, PriceButton, useListingLoad, useMarks, type ContractPick } from "./DerivativesListing";
import type { LiveStream } from "./useMarketStream";

/** How often the last marks (what a contract without a live quote shows) are fetched again. */
const MARKS_REFRESH_MS = 30_000;

const signed = (n: number | null) => (n === null ? "—" : `${n > 0 ? "+" : ""}${fmt(n)}`);

/** The Futures tab: a market switch when several markets list the root's futures, then that market's contracts. */
export function FuturesTab({
  instrument, entries, stream, onPickContract,
}: {
  /** The picked futures contract (or the root's front month); its root's contracts are listed. */
  instrument: { id: number; symbol: string };
  entries: DerivativesEntry[];
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
}) {
  const markets = entries.filter((e) => e.kind === "futures");
  const [venue, setVenue] = useState<string | null>(null);
  const entry = markets.find((e) => e.venue === venue) ?? markets[0];
  if (!entry) return null;
  return (
    <div className="flex h-full flex-col gap-2 rounded-md border bg-card p-3">
      <MarketSwitch markets={markets} venue={entry.venue} onChange={setVenue} />
      {/* keyed so a new pick or market asks for its own load once */}
      <FuturesMarket key={`${instrument.id}:${entry.venue}`} instrument={instrument} entry={entry} stream={stream} onPickContract={onPickContract} />
    </div>
  );
}

function FuturesMarket({
  instrument, entry, stream, onPickContract,
}: {
  instrument: { id: number; symbol: string };
  entry: DerivativesEntry;
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
}) {
  const load = useListingLoad(instrument.id, entry);
  const ready = entry.status === "ready" && entry.expiries.length > 0;

  const listed = useQuery<ListedFuture[]>({
    queryKey: ["/instruments", instrument.id, "futures", entry.venue],
    queryFn: () => api.get<ListedFuture[]>(`/instruments/${instrument.id}/futures?venue=${encodeURIComponent(entry.venue)}`),
    enabled: ready,
  });
  // The expiry sweep removes expired contracts later; until then they are not shown.
  // "Today" is the CME date, like the roll logic's (the futures markets seeded are CME's).
  const today = venueToday();
  const contracts = openContracts(listed.data ?? [], today);
  const front = frontMonth(contracts, today);

  // Live quotes for every listed contract, up to what one socket may watch.
  const ids = contracts.slice(0, MAX_WATCH).map((c) => c.instrument_id);
  const idsKey = ids.join(",");
  const { watch } = stream;
  useEffect(() => { watch(ids); }, [idsKey, watch]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => () => watch([]), [watch]);

  // Last marks of every listed contract: what one shows until (or without) a live quote.
  const marks = useMarks(contracts.map((c) => c.instrument_id), MARKS_REFRESH_MS);
  const quote = (id: number) => shownQuote(stream.quotes[id], marks.data?.[id]);
  // Basis compares the price each row's Last column shows with the front month's.
  const prices: Record<number, number | null> = {};
  for (const c of contracts) prices[c.instrument_id] = quote(c.instrument_id)?.last ?? null;
  const delayed = ids.some((id) => stream.quotes[id]?.delayed);

  const pick = (c: ListedFuture, side?: Side, price?: number | null) =>
    onPickContract({ id: String(c.instrument_id), symbol: c.symbol, venue: entry.venue, name: c.symbol, side, price: price ?? undefined, fromChain: true });

  const priceButton = (c: ListedFuture, field: "bid" | "ask") => {
    const q = quote(c.instrument_id);
    const price = q?.[field] ?? null;
    return (
      <TableCell className="p-0">
        <PriceButton field={field} price={price} live={!!q?.live} symbol={c.symbol}
          onClick={() => pick(c, field === "ask" ? "buy" : "sell", q?.live ? price : null)} />
      </TableCell>
    );
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-2">
      <ListingNotice symbol={instrument.symbol} entry={load.shown} retry={load.retry} />
      {ready && (
        <>
          <p className={cn("text-xs", delayed ? "text-warn" : "text-muted-foreground")}>{relayLine(entry, delayed)}</p>
          <div className="min-h-0 flex-1 overflow-auto">
            {listed.isLoading && <p className="p-3 text-xs text-muted-foreground">Loading the contracts…</p>}
            {listed.isSuccess && contracts.length === 0 && (
              <p className="p-3 text-xs text-muted-foreground">No futures available for {instrument.symbol}</p>
            )}
            {contracts.length > 0 && (
              <Table className="text-xs">
                <TableHeader>
                  <TableRow className="hover:bg-transparent">
                    <TableHead className="h-6">Contract</TableHead>
                    <TableHead className="h-6">Expiry</TableHead>
                    <TableHead className="h-6 text-right">Bid</TableHead>
                    <TableHead className="h-6 text-right">Ask</TableHead>
                    <TableHead className="h-6 text-right">Last</TableHead>
                    <TableHead className="h-6 text-right" title="Price minus the front month's">Basis</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {contracts.map((c) => {
                    const q = quote(c.instrument_id);
                    const isFront = c.instrument_id === front?.instrument_id;
                    return (
                      <TableRow key={c.instrument_id} aria-current={c.instrument_id === instrument.id ? "true" : undefined}
                        className={cn("border-0", c.instrument_id === instrument.id && "bg-primary/10")}>
                        <TableCell className="p-0">
                          {/* the contract itself: on the ticket without a side or price */}
                          <Button variant="ghost" size="sm" onClick={() => pick(c)} aria-label={`Put ${c.symbol} on the ticket`}
                            className="h-6 w-full justify-start rounded-none px-2 text-xs font-medium">
                            {c.symbol}
                            {isFront && <span className="text-[10px] font-normal text-muted-foreground">front</span>}
                          </Button>
                        </TableCell>
                        <TableCell className="num py-0.5 text-muted-foreground">{c.perpetual ? "perpetual" : c.expiry}</TableCell>
                        {priceButton(c, "bid")}
                        {priceButton(c, "ask")}
                        <TableCell className="num py-0.5 text-right text-muted-foreground">{fmt(q?.last)}</TableCell>
                        <TableCell className="num py-0.5 text-right">
                          {isFront ? "—" : signed(basisVsFrontMonth(c, contracts, prices, today))}
                        </TableCell>
                      </TableRow>
                    );
                  })}
                </TableBody>
              </Table>
            )}
          </div>
          <p className="text-xs text-muted-foreground">
            Click an ask to buy or a bid to sell (a live price sets the limit), or a contract to put it on the ticket. Basis is the price minus the front month's.
          </p>
        </>
      )}
    </div>
  );
}
