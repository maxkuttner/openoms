import { useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useQuery } from "@tanstack/react-query";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Calendar } from "@/components/ui/calendar";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { notify } from "../notify";
import { api } from "../../api/client";
import {
  atmIndex, chainIds, chainRoot, isInTheMoney, relayLine, shownQuote, strategyNet, visibleIds,
  type DerivativesEntry, type OptionChainRow,
} from "../../derivatives";
import { fromIso, quickExpiries, quickLabel, todayNy, toIso } from "../../optionExpiries";
import { chainStatus, usOptionsOpen, type ChainStatus } from "../../chainStatus";
import type { Side, StrategyLeg } from "../trading/types";
import type { UnderlyingRef } from "../../underlyingPrice";
import type { ChainQuote, ModelQuote } from "../../marketStream";
import { greeks as modelGreeks, impliedVol, yearsTo } from "../../optionModel";
import {
  atmIv, expectedMove, marketOf, PRESETS, presetLegs, skew25, smile,
  type Market, type ModelInputs, type PresetName,
} from "../../strategyModel";
import { SmileChart } from "./SmileChart";
import { VolSurface } from "./VolSurface";
import type { LiveStream } from "./useMarketStream";
import { fmt, ListingNotice, MarketSwitch, PriceButton, useListingLoad, useMarks, type ContractPick } from "./DerivativesListing";

/** Strikes either side of the money that get live quotes (the server's chain-quote budget). */
const QUOTED_STRIKES = 10;

/** The Options tab: a market switch when several markets list options, then that market's chain. */
/** Where the chain's analytics render (the Trade screen's bottom panel) and which tab it shows. */
export type OptionsAnalytics = { slot: HTMLElement | null; tab: string };

export function OptionsTab({
  underlying, entries, underlyingRef, stream, onPickContract, onPickLegs, analytics,
}: {
  underlying: { id: number; symbol: string };
  entries: DerivativesEntry[];
  /** The underlying's price and where it came from; picks the at-the-money strike. */
  underlyingRef: UnderlyingRef | null;
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
  onPickLegs: (legs: StrategyLeg[], market: Market | null) => void;
  analytics: OptionsAnalytics | null;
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
        underlyingRef={underlyingRef} stream={stream} onPickContract={onPickContract} onPickLegs={onPickLegs} analytics={analytics} />
    </div>
  );
}

function OptionsMarket({
  underlying, entry, underlyingRef, stream, onPickContract, onPickLegs, analytics,
}: {
  underlying: { id: number; symbol: string };
  entry: DerivativesEntry;
  underlyingRef: UnderlyingRef | null;
  stream: LiveStream;
  onPickContract: (pick: ContractPick) => void;
  onPickLegs: (legs: StrategyLeg[], market: Market | null) => void;
  analytics: OptionsAnalytics | null;
}) {
  const [chosenExpiry, setExpiry] = useState<string | null>(null);
  // null = the server's default root for the expiry (the underlying's own, if it lists it);
  // a new expiry goes back to it, since a root may not list every date (SPX monthlies vs SPXW)
  const [chosenRoot, setRoot] = useState<string | null>(null);
  const [mode, setMode] = useState<"single" | "strategy">("single");
  const [calendarOpen, setCalendarOpen] = useState(false);
  const [legs, setLegs] = useState<StrategyLeg[]>([]);
  const [view, setView] = useState<"prices" | "greeks">("prices");
  // The contract last put on the ticket from the chain: the panel's Greeks tab shows it.
  const [focus, setFocus] = useState<{ id: number; kind: "call" | "put"; strike: number; symbol: string } | null>(null);
  const tab = analytics?.tab ?? null;
  const [width, setWidth] = useState(2);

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
  // Opens on the first expiry after today: one that expires today has little time value left to read.
  const firstExpiry = quick.find((q) => q.date > today)?.date ?? quick[0]?.date ?? entry.expiries[0] ?? null;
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

  // The rate, dividend yield and expiry instant the server prices this expiry with.
  const inputs = useQuery<ModelInputs>({
    queryKey: ["/instruments", underlying.id, "options/model", entry.venue, expiry],
    queryFn: () => api.get<ModelInputs>(`/instruments/${underlying.id}/options/model?${new URLSearchParams({ venue: entry.venue, expiry: expiry! })}`),
    enabled: ready && expiry !== null,
    staleTime: 60_000,
  });
  const market = inputs.data && underlyingRef ? marketOf(inputs.data, underlyingRef.price) : null;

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

  // The smile from every strike's mid (live, else the last mark), else its last trade.
  const now = new Date();
  const two = (id: number | undefined) => {
    const q = quote(id);
    return q && q.bid != null && q.ask != null ? { bid: q.bid, ask: q.ask } : null;
  };
  const priced = (id: number | undefined) => {
    const q = quote(id);
    return q ? { bid: q.bid, ask: q.ask, last: q.last } : null;
  };
  const smilePoints = market
    ? smile(rows.map((r) => ({ strike: r.strike, call: priced(r.call?.instrument_id), put: priced(r.put?.instrument_id) })), market, now)
    : [];
  const atmVol = market ? atmIv(smilePoints, market.spot) : null;
  const years = market ? yearsTo(market.expiresAt, now) : 0;
  const move = market && atmVol !== null ? expectedMove(market.spot, atmVol, years) : null;
  const skew = tab === "smile" && market ? skew25(smilePoints, market, now) : null;

  /** The server's model values for a contract, else the same model run here on its mid. */
  function modelOf(id: number | undefined, kind: "call" | "put", strike: number): ModelQuote | null {
    if (id === undefined) return null;
    const live = stream.quotes[id]?.model;
    if (live) return live;
    const q = two(id);
    if (!q || !market) return null;
    const input = { kind, spot: market.spot, strike, years, rate: market.rate, div: market.div };
    const iv = impliedVol(input, (q.bid + q.ask) / 2);
    if (iv === null) return null;
    return { iv, ...modelGreeks({ ...input, vol: iv }), from: "mid" };
  }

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
  /** Replace the legs with a preset built around the at-the-money strike, `width` strikes apart. */
  function applyPreset(name: PresetName) {
    if (atm === null) {
      notify({ color: "amber", title: "No at-the-money strike", message: "Presets need the underlying's price." });
      return;
    }
    const built: StrategyLeg[] = [];
    for (const p of presetLegs(name, width)) {
      const row = rows[atm + p.offset];
      const leg = row ? legFor(row, p.kind, p.side) : null;
      if (!leg) {
        notify({ color: "amber", title: "Not enough strikes", message: "This chain has no contract that far from the money; try a smaller width." });
        return;
      }
      built.push({ ...leg, quantity: p.quantity });
    }
    setLegs(built);
  }

  function onCell(row: OptionChainRow, side: "call" | "put", tradeSide: Side) {
    const leg = legFor(row, side, tradeSide);
    if (!leg) return;
    if (mode === "single") {
      setFocus({ id: Number(leg.instrumentId), kind: side, strike: row.strike, symbol: leg.symbol });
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

  const greekCell = (row: OptionChainRow, side: "call" | "put", field: "iv" | "delta" | "theta") => {
    const contract = side === "call" ? row.call : row.put;
    const m = modelOf(contract?.instrument_id, side, row.strike);
    const itm = isInTheMoney(side, row.strike, underlyingRef?.price ?? null);
    const text = !m ? "—" : field === "iv" ? `${(m.iv * 100).toFixed(1)}%` : field === "delta" ? m.delta.toFixed(2) : m.theta.toFixed(3);
    return <TableCell key={`${side}${field}`} className={cn("num py-0.5 text-right text-muted-foreground", itm && "bg-primary/5")}>{text}</TableCell>;
  };
  const sideCells = (row: OptionChainRow, side: "call" | "put") => {
    const cells = view === "greeks"
      ? [greekCell(row, side, "iv"), greekCell(row, side, "delta"), greekCell(row, side, "theta"), priceCell(row, side, "bid"), priceCell(row, side, "ask")]
      : [priceCell(row, side, "last"), priceCell(row, side, "bid"), priceCell(row, side, "ask")];
    return side === "call" ? cells : cells.reverse();
  };
  const sideHeads = (side: "call" | "put") => {
    const heads = view === "greeks" ? ["IV", "Δ", "Θ/day", "Bid", "Ask"] : ["Last", "Bid", "Ask"];
    const ordered = side === "call" ? heads : [...heads].reverse();
    return ordered.map((h) => <TableHead key={side + h} className="h-6 text-right">{h}</TableHead>);
  };
  const span = view === "greeks" ? 5 : 3;

  /** The picked contract's greeks, else the at-the-money call and put. */
  function greekRows(): GreekRow[] {
    if (focus && rows.some((r) => r.call?.instrument_id === focus.id || r.put?.instrument_id === focus.id)) {
      return [{ symbol: focus.symbol, model: modelOf(focus.id, focus.kind, focus.strike) }];
    }
    const row = atm === null ? undefined : rows[atm];
    if (!row) return [];
    return (["call", "put"] as const).flatMap((k) => {
      const c = k === "call" ? row.call : row.put;
      return c ? [{ symbol: c.symbol, model: modelOf(c.instrument_id, k, row.strike) }] : [];
    });
  }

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
            <ToggleGroup type="single" variant="outline" size="sm" value={view}
              onValueChange={(v) => { if (v) setView(v as typeof view); }} aria-label="Chain view">
              <ToggleGroupItem value="prices">Prices</ToggleGroupItem>
              <ToggleGroupItem value="greeks">Greeks</ToggleGroupItem>
            </ToggleGroup>
            <ToggleGroup type="single" variant="outline" size="sm" value={mode}
              onValueChange={(v) => { if (v) { setMode(v as "single" | "strategy"); setLegs([]); } }} aria-label="Order mode">
              <ToggleGroupItem value="single">Single</ToggleGroupItem>
              <ToggleGroupItem value="strategy">Strategy</ToggleGroupItem>
            </ToggleGroup>
          </div>
          <StatusLine quotes={watched} underlyingRef={underlyingRef} />
          {atmVol !== null && move !== null && (
            <div className="num flex flex-wrap gap-3 text-xs" aria-label="Volatility">
              <span>ATM IV {(atmVol * 100).toFixed(1)}%</span>
              <span>Expected move ±{fmt(move)} ({((move / market!.spot) * 100).toFixed(1)}%) by expiry</span>
            </div>
          )}
          <p className={cn("text-xs", delayed ? "text-warn" : "text-muted-foreground")}>{relayLine(entry, delayed)}</p>
          {analytics?.slot && createPortal(
            <div className="flex h-full min-h-0 flex-col gap-2">
              <p className="num text-xs text-muted-foreground">{underlying.symbol} options · exp {expiry}</p>
              {tab === "smile" && <SmileChart points={smilePoints} spot={market?.spot ?? null} skew={skew} closed={!usOptionsOpen(now)} />}
              {(tab === "term" || tab === "surface") && <VolSurface underlyingId={underlying.id} venue={entry.venue} view={tab} />}
              {tab === "greeks" && <ContractGreeks rows={greekRows()} />}
            </div>,
            analytics.slot,
          )}
          <div ref={scroller} className="min-h-0 flex-1 overflow-auto">
            {chain.isLoading && <p className="p-3 text-xs text-muted-foreground">Loading the chain…</p>}
            {chain.isSuccess && rows.length === 0 && (
              <p className="p-3 text-xs text-muted-foreground">{root ? `No ${root} contracts on ${expiry}` : `No contracts on ${expiry}`}</p>
            )}
            {rows.length > 0 && (
              <Table className="text-xs">
                <TableHeader>
                  <TableRow className="hover:bg-transparent">
                    <TableHead colSpan={span} className="h-6 text-center">Calls</TableHead>
                    <TableHead className="h-6" />
                    <TableHead colSpan={span} className="h-6 text-center">Puts</TableHead>
                  </TableRow>
                  <TableRow className="hover:bg-transparent">
                    {sideHeads("call")}
                    <TableHead className="h-6 text-center">Strike</TableHead>
                    {sideHeads("put")}
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {rows.map((row, i) => (
                    <TableRow key={row.strike} aria-current={i === atm ? "true" : undefined}
                      className={cn("border-0 hover:bg-transparent", i === atm && "border-l-2 border-primary bg-muted font-medium")}>
                      {sideCells(row, "call")}
                      <TableCell className={cn("num py-0.5 text-center", i === atm && "text-primary")}>
                        {row.strike}{i === atm && <span className="ml-1 text-xs font-normal">ATM</span>}
                      </TableCell>
                      {sideCells(row, "put")}
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </div>
          {mode === "strategy" && (
            <div className="flex flex-wrap items-center gap-2 text-xs">
              <Select value="" onValueChange={(v) => applyPreset(v as PresetName)}>
                <SelectTrigger size="sm" className="w-40" aria-label="Strategy preset"><SelectValue placeholder="Preset…" /></SelectTrigger>
                <SelectContent>{PRESETS.map((p) => <SelectItem key={p.name} value={p.name}>{p.label}</SelectItem>)}</SelectContent>
              </Select>
              <Select value={String(width)} onValueChange={(v) => setWidth(Number(v))}>
                <SelectTrigger size="sm" className="w-36" aria-label="Preset width"><SelectValue /></SelectTrigger>
                <SelectContent>{[1, 2, 3, 4, 5].map((w) => <SelectItem key={w} value={String(w)}>{w} {w === 1 ? "strike" : "strikes"} wide</SelectItem>)}</SelectContent>
              </Select>
              {legs.length === 0 ? null : (
                <>
                  <span>{legs.length} {legs.length === 1 ? "leg" : "legs"}</span>
                  <span className="num text-muted-foreground">
                    {net === null ? "net —" : `net ${fmt(Math.abs(net))} ${net >= 0 ? "debit" : "credit"} · $${(Math.abs(net) * 100).toFixed(0)}`}
                  </span>
                  <Button variant="ghost" size="sm" onClick={() => setLegs([])}>Clear</Button>
                  <Button size="sm" className="ml-auto" onClick={() => onPickLegs(legs, market)}>Open strategy ticket</Button>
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

type GreekRow = { symbol: string; model: ModelQuote | null };

/** IV and greeks per contract (the server's model, else the same model on the mid). */
function ContractGreeks({ rows }: { rows: GreekRow[] }) {
  const cell = (m: ModelQuote | null, f: (m: ModelQuote) => string) => (
    <TableCell className="num py-0.5 text-right">{m ? f(m) : "—"}</TableCell>
  );
  return (
    <Table className="text-xs">
      <TableHeader>
        <TableRow className="hover:bg-transparent">
          {["Contract", "IV", "Δ", "Γ", "Θ/day", "Vega"].map((h, i) => (
            <TableHead key={h} className={cn("h-6", i > 0 && "text-right")}>{h}</TableHead>
          ))}
        </TableRow>
      </TableHeader>
      <TableBody>
        {rows.map((r) => (
          <TableRow key={r.symbol}>
            <TableCell className="py-0.5">{r.symbol}</TableCell>
            {cell(r.model, (m) => `${(m.iv * 100).toFixed(1)}%`)}
            {cell(r.model, (m) => m.delta.toFixed(3))}
            {cell(r.model, (m) => m.gamma.toFixed(4))}
            {cell(r.model, (m) => m.theta.toFixed(3))}
            {cell(r.model, (m) => m.vega.toFixed(3))}
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}
