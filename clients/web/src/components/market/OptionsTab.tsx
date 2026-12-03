import { useEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { api } from "../../api/client";
import {
  atmIndex, chainIds, chainRoot, chunks, isInTheMoney, needsSource, quoteFromMark, relayLine, statusCopy, visibleIds, withLoadError,
  type DerivativesEntry, type MarkPrices, type OptionChainRow,
} from "../../derivatives";
import type { ChainQuote } from "../../marketStream";
import type { Side, StrategyLeg } from "../trading/types";
import type { LiveStream } from "./useMarketStream";

/** Strikes either side of the money that get live quotes (the server's chain-quote budget). */
const QUOTED_STRIKES = 10;
/** How often to ask again while a market's contracts are still loading. */
const LOADING_POLL_MS = 2000;
/** Contract ids per /marks request (keeps the URL short on long chains). */
const MARKS_PER_REQUEST = 150;

/** A contract the trader clicked, for the order ticket: buy at the ask, sell at the bid. */
export type ContractPick = { id: string; symbol: string; venue: string; name: string; side: Side; price?: number; fromChain: true };

const fmt = (n: number | null | undefined) =>
  n === null || n === undefined ? "—" : n.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });

/** The markets listing options or futures on an instrument; polled while any of them is loading. */
export function useDerivatives(instrumentId: number | null) {
  return useQuery<DerivativesEntry[]>({
    queryKey: ["/instruments", instrumentId, "derivatives"],
    queryFn: () => api.get<DerivativesEntry[]>(`/instruments/${instrumentId}/derivatives`),
    enabled: instrumentId !== null,
    refetchInterval: (q) => (q.state.data?.some((e) => e.status === "loading") ? LOADING_POLL_MS : false),
  });
}

/** The Options tab: a market switch when several markets list options, then that market's chain. */
export function OptionsTab({
  underlying, entries, underlyingPrice, stream, onPickContract, onPickLegs,
}: {
  underlying: { id: number; symbol: string };
  entries: DerivativesEntry[];
  /** The price the Trade header shows; picks the at-the-money strike. */
  underlyingPrice: number | null;
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
  onPickLegs: (legs: StrategyLeg[]) => void;
}) {
  const markets = entries.filter((e) => e.kind === "options");
  const [venue, setVenue] = useState<string | null>(null);
  const entry = markets.find((e) => e.venue === venue) ?? markets[0];
  if (!entry) return null;
  return (
    <div className="flex h-full flex-col gap-2 rounded-md border bg-card p-3">
      {markets.length > 1 && (
        <ToggleGroup type="single" variant="outline" size="sm" value={entry.venue} onValueChange={(v) => v && setVenue(v)} aria-label="Market">
          {markets.map((m) => <ToggleGroupItem key={m.venue} value={m.venue}>{m.market_label}</ToggleGroupItem>)}
        </ToggleGroup>
      )}
      {/* keyed so a new underlying or market starts from its own first expiry, root and no legs */}
      <OptionsMarket key={`${underlying.id}:${entry.venue}`} underlying={underlying} entry={entry}
        underlyingPrice={underlyingPrice} stream={stream} onPickContract={onPickContract} onPickLegs={onPickLegs} />
    </div>
  );
}

/** The notice for a listing that has no grid to show (or no quotes for it), with what to do about it. */
function ListingNotice({ underlying, entry, retry }: { underlying: { id: number; symbol: string }; entry: DerivativesEntry; retry: () => void }) {
  const text = statusCopy(entry, underlying.symbol);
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

function OptionsMarket({
  underlying, entry, underlyingPrice, stream, onPickContract, onPickLegs,
}: {
  underlying: { id: number; symbol: string };
  entry: DerivativesEntry;
  underlyingPrice: number | null;
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
  onPickLegs: (legs: StrategyLeg[]) => void;
}) {
  const [chosenExpiry, setExpiry] = useState<string | null>(null);
  // null = the server's default root for the expiry (the underlying's own, if it lists it);
  // a new expiry goes back to it, since a root may not list every date (SPX monthlies vs SPXW)
  const [chosenRoot, setRoot] = useState<string | null>(null);
  const [mode, setMode] = useState<"single" | "strategy">("single");
  const [legs, setLegs] = useState<StrategyLeg[]>([]);

  const ready = entry.status === "ready" && entry.expiries.length > 0;

  // Contracts load when the tab opens, not on the header pick: a listing never loaded is
  // started once here (this component is keyed per underlying and market); Retry asks again.
  const qc = useQueryClient();
  // Set when the load request itself is refused: the listing would otherwise read "not_loaded"
  // (shown as loading) forever. Shown as a failed load with Retry.
  const [loadError, setLoadError] = useState<string | null>(null);
  const startLoad = () => {
    setLoadError(null);
    api.post(`/instruments/${underlying.id}/derivatives/${encodeURIComponent(entry.venue)}/${entry.kind}/load`, {})
      .then(() => qc.invalidateQueries({ queryKey: ["/instruments", underlying.id, "derivatives"] }))
      .catch((err) => setLoadError(err instanceof Error ? err.message : String(err)));
  };
  const loadAsked = useRef(false);
  useEffect(() => {
    if (entry.status !== "not_loaded" || loadAsked.current) return;
    loadAsked.current = true;
    startLoad();
  }, [entry.status]); // eslint-disable-line react-hooks/exhaustive-deps
  const expiry = chosenExpiry && entry.expiries.includes(chosenExpiry) ? chosenExpiry : entry.expiries[0] ?? null;

  const chain = useQuery<OptionChainRow[]>({
    queryKey: ["/instruments", underlying.id, "options", entry.venue, expiry, chosenRoot],
    queryFn: () => {
      const q = new URLSearchParams({ venue: entry.venue, expiry: expiry! });
      if (chosenRoot) q.set("root", chosenRoot);
      return api.get<OptionChainRow[]>(`/instruments/${underlying.id}/options?${q}`);
    },
    enabled: ready && expiry !== null,
  });
  const rows = chain.data ?? [];
  const root = chosenRoot ?? chainRoot(rows);
  const atm = atmIndex(rows.map((r) => r.strike), underlyingPrice);

  // Live quotes for the rows near the money only; the key keeps an unchanged set from being re-sent.
  const ids = visibleIds(rows, atm, QUOTED_STRIKES);
  const idsKey = ids.join(",");
  const { watch } = stream;
  useEffect(() => { watch(ids); }, [idsKey, watch]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => () => watch([]), [watch]);

  // Last marks for the whole chain, once per expiry and root: what strikes outside the live window show.
  const marks = useQuery<Record<number, MarkPrices>>({
    queryKey: ["/marks", "option-chain", underlying.id, entry.venue, expiry, chosenRoot],
    queryFn: async () => {
      const pages = await Promise.all(chunks(chainIds(rows), MARKS_PER_REQUEST).map((ids) =>
        api.get<(MarkPrices & { instrument_id: number })[]>(`/marks?instrument_ids=${ids.join(",")}`)));
      const byId: Record<number, MarkPrices> = {};
      for (const m of pages.flat()) byId[m.instrument_id] = m;
      return byId;
    },
    enabled: rows.length > 0,
    staleTime: Infinity,
  });

  // A live quote wins; otherwise the contract's last mark, if it has one. `live` says which:
  // only a live price may go on the ticket (a mark can be hours old).
  type ShownQuote = Pick<ChainQuote, "bid" | "ask" | "last"> & { live: boolean };
  const quote = (id: number | undefined): ShownQuote | undefined => {
    if (id === undefined) return undefined;
    const live = stream.quotes[id];
    if (live) return { ...live, live: true };
    const mark = marks.data?.[id];
    return mark ? { ...quoteFromMark(mark), live: false } : undefined;
  };
  const delayed = ids.some((id) => stream.quotes[id]?.delayed);

  // Bring the money into view once per chain, or once the first price arrives (not on every tick).
  const scroller = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const box = scroller.current;
    // shadcn's TableRow takes no ref (React 18), so the ATM row is found by its marker
    const row = box?.querySelector('[aria-current="true"]');
    if (!box || !row) return;
    const b = box.getBoundingClientRect();
    const r = row.getBoundingClientRect();
    box.scrollTop += r.top - b.top - b.height / 2 + r.height / 2;
  }, [chain.data, atm === null]); // eslint-disable-line react-hooks/exhaustive-deps

  function legFor(row: OptionChainRow, side: "call" | "put", tradeSide: Side): StrategyLeg | null {
    const contract = side === "call" ? row.call : row.put;
    if (!contract || !expiry) return null;
    const q = quote(contract.instrument_id);
    return {
      instrumentId: String(contract.instrument_id),
      symbol: contract.symbol,
      optionKind: side === "call" ? "CALL" : "PUT",
      strike: row.strike,
      expiry,
      side: tradeSide,
      // a mark-only cell puts the contract on without a price: the trader sets it
      referencePrice: q?.live ? (tradeSide === "buy" ? q.ask : q.bid) ?? null : null,
    };
  }

  const picked = (row: OptionChainRow, side: "call" | "put", tradeSide: Side) => {
    const id = String((side === "call" ? row.call : row.put)?.instrument_id);
    return mode === "strategy" && legs.some((l) => l.instrumentId === id && l.side === tradeSide);
  };

  /** A bid or ask click: Single puts the contract on the ticket at that price; Strategy adds or removes a leg. */
  function onCell(row: OptionChainRow, side: "call" | "put", tradeSide: Side) {
    const leg = legFor(row, side, tradeSide);
    if (!leg) return;
    if (mode === "single") {
      onPickContract({
        id: leg.instrumentId, symbol: leg.symbol, venue: entry.venue, name: leg.symbol, side: tradeSide, fromChain: true,
        price: leg.referencePrice ?? undefined,
      });
      return;
    }
    const same = (l: StrategyLeg) => l.instrumentId === leg.instrumentId && l.side === leg.side;
    setLegs(legs.some(same) ? legs.filter((l) => !same(l)) : [...legs, leg]);
  }

  // Calls read outward from the strike (ask, bid, last), puts the same way mirrored.
  const priceCell = (row: OptionChainRow, side: "call" | "put", field: "bid" | "ask" | "last") => {
    const contract = side === "call" ? row.call : row.put;
    const q = quote(contract?.instrument_id);
    const itm = isInTheMoney(side, row.strike, underlyingPrice);
    const base = cn("num py-0.5 text-right", itm && "bg-muted/60", (!contract || !q?.live) && "text-muted-foreground");
    if (field === "last") return <TableCell key={`${side}last`} className={cn(base, "text-muted-foreground")}>{fmt(q?.last)}</TableCell>;
    const tradeSide: Side = field === "ask" ? "buy" : "sell";
    const price = field === "ask" ? q?.ask : q?.bid;
    return (
      <TableCell key={`${side}${field}`} className={cn(base, "p-0")}>
        <Button variant="ghost" size="sm" disabled={!contract} onClick={() => onCell(row, side, tradeSide)}
          aria-label={contract ? `${tradeSide === "buy" ? "Buy" : "Sell"} ${contract.symbol}${q?.live ? ` at the ${field}` : ""}` : undefined}
          className={cn("num h-6 w-full justify-end rounded-none px-2 text-xs font-normal",
            q?.live ? (field === "ask" ? "text-buy" : "text-sell") : "text-muted-foreground",
            picked(row, side, tradeSide) && (tradeSide === "buy" ? "bg-buy/15" : "bg-sell/15"))}>
          {fmt(price)}
        </Button>
      </TableCell>
    );
  };

  const net = legs.reduce((sum, l) => sum + (l.referencePrice ?? 0) * (l.side === "buy" ? 1 : -1), 0);

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-2">
      <ListingNotice underlying={underlying} entry={withLoadError(entry, loadError)} retry={startLoad} />
      {ready && (
        <>
          <div className="flex flex-wrap items-center gap-2">
            {/* long chains list dozens of expiries: one row that scrolls sideways */}
            <div className="min-w-0 flex-1 overflow-x-auto">
              <ToggleGroup type="single" variant="outline" size="sm" value={expiry ?? ""} onValueChange={(v) => { if (v) { setExpiry(v); setRoot(null); } }} aria-label="Expiry">
                {entry.expiries.map((e) => <ToggleGroupItem key={e} value={e} className="num">{e}</ToggleGroupItem>)}
              </ToggleGroup>
            </div>
            {entry.roots.length > 1 && (
              <Select value={root ?? ""} onValueChange={(v) => setRoot(v)}>
                <SelectTrigger size="sm" className="w-28" aria-label="Option root"><SelectValue placeholder="Root" /></SelectTrigger>
                <SelectContent>{entry.roots.map((r) => <SelectItem key={r} value={r}>{r}</SelectItem>)}</SelectContent>
              </Select>
            )}
            <ToggleGroup type="single" variant="outline" size="sm" value={mode}
              onValueChange={(v) => { if (v) { setMode(v as "single" | "strategy"); setLegs([]); } }} aria-label="Order mode">
              <ToggleGroupItem value="single">Single</ToggleGroupItem>
              <ToggleGroupItem value="strategy">Strategy</ToggleGroupItem>
            </ToggleGroup>
          </div>
          <p className={cn("text-xs", delayed ? "text-warn" : "text-muted-foreground")}>{relayLine(entry, delayed)}</p>
          <div ref={scroller} className="min-h-0 flex-1 overflow-auto">
            {chain.isLoading && <p className="p-3 text-xs text-muted-foreground">Loading the chain…</p>}
            {chain.isSuccess && rows.length === 0 && (
              <p className="p-3 text-xs text-muted-foreground">{root ? `No ${root} contracts on ${expiry}` : `No contracts on ${expiry}`}</p>
            )}
            {rows.length > 0 && (
              <Table className="text-xs">
                <TableHeader>
                  <TableRow className="hover:bg-transparent">
                    <TableHead colSpan={3} className="h-6 text-center">Calls</TableHead>
                    <TableHead className="h-6" />
                    <TableHead colSpan={3} className="h-6 text-center">Puts</TableHead>
                  </TableRow>
                  <TableRow className="hover:bg-transparent">
                    <TableHead className="h-6 text-right">Last</TableHead>
                    <TableHead className="h-6 text-right">Bid</TableHead>
                    <TableHead className="h-6 text-right">Ask</TableHead>
                    <TableHead className="h-6 text-center">Strike</TableHead>
                    <TableHead className="h-6 text-right">Bid</TableHead>
                    <TableHead className="h-6 text-right">Ask</TableHead>
                    <TableHead className="h-6 text-right">Last</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {rows.map((row, i) => (
                    <TableRow key={row.strike} aria-current={i === atm ? "true" : undefined}
                      className={cn("border-0 hover:bg-transparent", i === atm && "border-y border-primary/60")}>
                      {priceCell(row, "call", "last")}
                      {priceCell(row, "call", "bid")}
                      {priceCell(row, "call", "ask")}
                      <TableCell className={cn("num py-0.5 text-center font-medium", i === atm && "bg-primary/10 text-primary")}>
                        {row.strike}{i === atm && <span className="ml-1 text-[10px] font-normal">ATM</span>}
                      </TableCell>
                      {priceCell(row, "put", "bid")}
                      {priceCell(row, "put", "ask")}
                      {priceCell(row, "put", "last")}
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </div>
          {mode === "single" ? (
            <p className="text-xs text-muted-foreground">Click an ask to buy or a bid to sell; the contract goes on the ticket at that price (greyed prices are last marks, not live: no price is set).</p>
          ) : (
            <div className="flex flex-wrap items-center gap-2 text-xs">
              {legs.length === 0 ? (
                <span className="text-muted-foreground">Click asks to buy and bids to sell; each click adds a leg.</span>
              ) : (
                <>
                  <span>{legs.length} {legs.length === 1 ? "leg" : "legs"}</span>
                  <span className="num text-muted-foreground">net {fmt(Math.abs(net))} {net >= 0 ? "debit" : "credit"}</span>
                  <Button variant="ghost" size="sm" onClick={() => setLegs([])}>Clear</Button>
                  <Button size="sm" className="ml-auto" onClick={() => onPickLegs(legs)}>Open strategy ticket</Button>
                </>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );
}
