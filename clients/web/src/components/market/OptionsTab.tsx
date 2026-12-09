import { useEffect, useMemo, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Calendar } from "@/components/ui/calendar";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { api } from "../../api/client";
import {
  atmIndex, chainIds, chainRoot, isInTheMoney, relayLine, shownQuote, strategyNet, visibleIds,
  type DerivativesEntry, type OptionChainRow,
} from "../../derivatives";
import { fromIso, quickExpiries, quickLabel, todayNy, toIso } from "../../optionExpiries";
import { chainStatus, type ChainStatus } from "../../chainStatus";
import type { Side, StrategyLeg } from "../trading/types";
import type { UnderlyingRef } from "../../underlyingPrice";
import type { ChainQuote } from "../../marketStream";
import type { LiveStream } from "./useMarketStream";
import { fmt, ListingNotice, MarketSwitch, PriceButton, useListingLoad, useMarks, type ContractPick } from "./DerivativesListing";

/** Strikes either side of the money that get live quotes (the server's chain-quote budget). */
const QUOTED_STRIKES = 10;

/** The Options tab: a market switch when several markets list options, then that market's chain. */
export function OptionsTab({
  underlying, entries, underlyingRef, stream, onPickContract, onPickLegs,
}: {
  underlying: { id: number; symbol: string };
  entries: DerivativesEntry[];
  /** The underlying's price and where it came from; picks the at-the-money strike. */
  underlyingRef: UnderlyingRef | null;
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
      <MarketSwitch markets={markets} venue={entry.venue} onChange={setVenue} />
      {/* keyed so a new underlying or market starts from its own first expiry, root and no legs */}
      <OptionsMarket key={`${underlying.id}:${entry.venue}`} underlying={underlying} entry={entry}
        underlyingRef={underlyingRef} stream={stream} onPickContract={onPickContract} onPickLegs={onPickLegs} />
    </div>
  );
}

function OptionsMarket({
  underlying, entry, underlyingRef, stream, onPickContract, onPickLegs,
}: {
  underlying: { id: number; symbol: string };
  entry: DerivativesEntry;
  underlyingRef: UnderlyingRef | null;
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
  onPickLegs: (legs: StrategyLeg[]) => void;
}) {
  const [chosenExpiry, setExpiry] = useState<string | null>(null);
  // null = the server's default root for the expiry (the underlying's own, if it lists it);
  // a new expiry goes back to it, since a root may not list every date (SPX monthlies vs SPXW)
  const [chosenRoot, setRoot] = useState<string | null>(null);
  const [mode, setMode] = useState<"single" | "strategy">("single");
  const [calendarOpen, setCalendarOpen] = useState(false);
  const [legs, setLegs] = useState<StrategyLeg[]>([]);

  const ready = entry.status === "ready" && entry.expiries.length > 0;

  // contracts load as the tab opens (this component is keyed per underlying and market)
  const load = useListingLoad(underlying.id, entry);
  // New York date, rechecked each minute so a tab left open past midnight moves on.
  const [today, setToday] = useState(todayNy);
  useEffect(() => {
    const t = setInterval(() => setToday(todayNy()), 60_000);
    return () => clearInterval(t);
  }, []);
  // The quick buttons and the calendar's enabled days come from the listed expiries.
  const quick = useMemo(() => quickExpiries(entry.expiries, today), [entry.expiries, today]);
  const listed = useMemo(() => new Set(entry.expiries), [entry.expiries]);
  const firstExpiry = quick[0]?.date ?? entry.expiries[0] ?? null;
  const expiry = chosenExpiry && entry.expiries.includes(chosenExpiry) ? chosenExpiry : firstExpiry;
  const otherPicked = expiry !== null && !quick.some((q) => q.date === expiry);
  function pickExpiry(date: string) {
    setExpiry(date);
    setRoot(null);
  }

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
  const atm = atmIndex(rows.map((r) => r.strike), underlyingRef?.price ?? null);

  // Live quotes for the rows near the money only; the key keeps an unchanged set from being re-sent.
  const ids = visibleIds(rows, atm, QUOTED_STRIKES);
  const idsKey = ids.join(",");
  const { watch } = stream;
  useEffect(() => { watch(ids); }, [idsKey, watch]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => () => watch([]), [watch]);

  // Last marks for the whole chain, once per chain: what strikes outside the live window show.
  const marks = useMarks(chainIds(rows));
  const quote = (id: number | undefined) => (id === undefined ? undefined : shownQuote(stream.quotes[id], marks.data?.[id]));
  const delayed = ids.some((id) => stream.quotes[id]?.delayed);
  const watched = ids.flatMap((id) => (stream.quotes[id] ? [stream.quotes[id]] : []));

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
    const itm = isInTheMoney(side, row.strike, underlyingRef?.price ?? null);
    const base = cn("num py-0.5 text-right", itm && "bg-primary/5", (!contract || !q?.live) && "text-muted-foreground");
    if (field === "last") return <TableCell key={`${side}last`} className={cn(base, "text-muted-foreground")}>{fmt(q?.last)}</TableCell>;
    const tradeSide: Side = field === "ask" ? "buy" : "sell";
    return (
      <TableCell key={`${side}${field}`} className={cn(base, "p-0")}>
        <PriceButton field={field} price={q?.[field]} live={!!q?.live} symbol={contract?.symbol ?? null}
          picked={picked(row, side, tradeSide)} onClick={() => onCell(row, side, tradeSide)} />
      </TableCell>
    );
  };

  // No net while any leg lacks a price: summing it as 0 would show a wrong debit or credit.
  const net = strategyNet(legs);

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-2">
      <ListingNotice symbol={underlying.symbol} entry={load.shown} retry={load.retry} />
      {ready && (
        <>
          <div className="flex flex-wrap items-center gap-2">
            <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1" role="group" aria-label="Expiry">
              {quick.map((q) => (
                <Button key={q.tag} type="button" size="sm" className="num" variant={q.date === expiry ? "default" : "outline"}
                  aria-pressed={q.date === expiry} onClick={() => pickExpiry(q.date)}>{quickLabel(q)}</Button>
              ))}
              <Popover open={calendarOpen} onOpenChange={setCalendarOpen}>
                <PopoverTrigger asChild>
                  <Button type="button" size="sm" className="num" variant={otherPicked ? "default" : "outline"}>
                    {otherPicked ? `Other · ${expiry}` : "Other date…"}
                  </Button>
                </PopoverTrigger>
                <PopoverContent className="w-auto p-0" align="start">
                  <Calendar mode="single" selected={expiry ? fromIso(expiry) : undefined}
                    defaultMonth={fromIso(expiry ?? firstExpiry ?? today)}
                    disabled={(d) => !listed.has(toIso(d))}
                    onSelect={(d) => { if (d) { pickExpiry(toIso(d)); setCalendarOpen(false); } }} />
                </PopoverContent>
              </Popover>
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
          <StatusLine quotes={watched} underlyingRef={underlyingRef} />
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
                      className={cn("border-0 hover:bg-transparent", i === atm && "border-l-2 border-primary bg-muted font-medium")}>
                      {priceCell(row, "call", "last")}
                      {priceCell(row, "call", "bid")}
                      {priceCell(row, "call", "ask")}
                      <TableCell className={cn("num py-0.5 text-center font-medium", i === atm && "text-primary")}>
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
                  <span className="num text-muted-foreground">
                    {net === null ? "net —" : `net ${fmt(Math.abs(net))} ${net >= 0 ? "debit" : "credit"}`}
                  </span>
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

const TONE: Record<ChainStatus["tone"], string> = {
  buy: "text-buy",
  warn: "text-warn",
  sell: "text-sell",
  muted: "text-muted-foreground",
};

/** Data state of the chain, the underlying price that picks the ATM row, and what to do about it. */
function StatusLine({ quotes, underlyingRef }: { quotes: ChainQuote[]; underlyingRef: UnderlyingRef | null }) {
  // The clock lives here, so the one-second tick re-renders this line only.
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), 1000);
    return () => clearInterval(t);
  }, []);
  const status = chainStatus(quotes, now);
  return (
    <div className="flex flex-col gap-0.5 text-xs" role="status" aria-live="polite">
      <div className="flex flex-wrap items-center gap-2">
        <Badge variant="outline" className={TONE[status.tone]}>{status.label}</Badge>
        <span>{status.headline}</span>
        <span className="num text-muted-foreground">
          {underlyingRef ? `Underlying ${fmt(underlyingRef.price)} · ${underlyingRef.basis}` : "Underlying · no price"}
        </span>
      </div>
      {status.guidance && <p className="text-xs text-muted-foreground">{status.guidance}</p>}
    </div>
  );
}
