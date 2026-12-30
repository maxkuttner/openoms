import { useEffect, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { cn } from "@/lib/utils";
import { notifyError, useFutureRoots } from "../../api/hooks";
import { Search, Star } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Command, CommandEmpty, CommandGroup, CommandInput, CommandItem, CommandList } from "@/components/ui/command";
import { Kbd } from "@/components/ui/kbd";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { useDebounced } from "@/lib/useDebounced";
import { Link } from "react-router-dom";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { api } from "../../api/client";
import { headerPriceSource, markPriceFields } from "../../venueSources";
import { headerQuote, type HeaderQuote, type StreamState } from "../../marketStream";
import { rootPick, searchRootEntries } from "../../futures";
import type { MarkRow } from "./types";
import type { BlotterRow } from "../../api/types";
import { useLive } from "../../api/liveUpdates";
import { TERMINAL } from "../../orders";
import { workingCount } from "../../analytics";
import type { SearchInstrument } from "./types";

export type PickedInstrument = { id: string; symbol: string; venue: string; name: string };

const fmt = (n: number) => n.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: n < 10 ? 4 : 2 });

function Stat({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex flex-col gap-0.5">
      <span className="text-xs text-muted-foreground">{label}</span>
      <span className="num text-sm">{children}</span>
    </div>
  );
}

/** Where the header's price comes from: "IBKR · live" or "IBKR · delayed" while the stream
 *  quotes, else the stored price ("IBKR · close 12-04", "IBKR · 2 s"), or "No price" and why. */
function PriceSource({ mark, stream }: { mark: MarkRow | null; stream: StreamState }) {
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), 1000);
    return () => clearInterval(t);
  }, []);
  const p = markPriceFields(mark);
  const l = headerPriceSource(mark, stream, now);
  return (
    <div className="ml-auto flex flex-col items-end gap-0.5">
      <span className="text-xs text-muted-foreground">Price source</span>
      {p.mark === null ? (
        <span className="text-sm text-sell">
          No price{mark?.no_price_reason ? `: ${mark.no_price_reason}` : ""} ·{" "}
          <Link to="/admin/data-feeds" className="underline-offset-2 hover:underline">Data feeds</Link>
        </span>
      ) : (
        <Tooltip>
          <TooltipTrigger asChild>
            <button type="button" aria-label={`Price source: ${l.sub}`}
              className={cn("num cursor-help rounded-sm text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring/50", l.tone === "warn" ? "text-warn" : "")}>
              {l.sub}
            </button>
          </TooltipTrigger>
          <TooltipContent>{l.details.map((line) => <div key={line}>{line}</div>)}</TooltipContent>
        </Tooltip>
      )}
    </div>
  );
}

type WatchRow = { instrument_id: string; symbol: string; venue: string; name: string };

/** True when a key press lands in a text field, where "/" must type a slash. */
const typing = (e: KeyboardEvent) => {
  const el = e.target as HTMLElement | null;
  return !!el && (el.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(el.tagName));
};

/**
 * Command-style instrument search: watchlist suggestions while empty, then futures roots
 * (a root picks its front month) and server matches as you type. "/" opens it.
 * Options and futures of the pick are in the Trade screen's tabs.
 */
function InstrumentPicker({
  instrument, onPick,
}: {
  instrument: PickedInstrument | null;
  onPick: (i: PickedInstrument) => void;
}) {
  const [open, setOpen] = useState(false);
  const [q, setQ] = useState("");
  const term = useDebounced(q.trim(), 200);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "/" && !e.metaKey && !e.ctrlKey && !typing(e)) { e.preventDefault(); setOpen(true); }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  const watch = useQuery({ queryKey: ["/watchlist"], queryFn: () => api.get<WatchRow[]>("/watchlist"), enabled: open });
  const found = useQuery({
    queryKey: ["/instruments", "picker", term],
    queryFn: () => api.get<SearchInstrument[]>(`/instruments?search=${encodeURIComponent(term)}&limit=20`),
    enabled: open && term.length > 0,
  });
  // Roots are not instruments: matched here, they pick their front-month contract.
  const roots = useFutureRoots();
  const rootHits = searchRootEntries(term, open ? roots.data ?? [] : []);
  const qc = useQueryClient();
  const watched = new Set((watch.data ?? []).map((w) => w.instrument_id));
  const toggleWatch = (id: string) => (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    (watched.has(id) ? api.del(`/watchlist/${id}`) : api.post("/watchlist", { instrument_id: id }))
      .then(() => qc.invalidateQueries({ queryKey: ["/watchlist"] }))
      .catch(notifyError);
  };
  const star = (id: string) => (
    <button type="button" aria-label={watched.has(id) ? "Remove from watchlist" : "Add to watchlist"}
      onPointerDown={(e) => e.stopPropagation()} onClick={toggleWatch(id)} className="rounded p-0.5 hover:bg-muted">
      <Star className={cn("size-4", watched.has(id) ? "fill-warn text-warn" : "text-muted-foreground")} />
    </button>
  );
  const pick = (i: PickedInstrument) => { setOpen(false); setQ(""); onPick(i); };
  const watchRows = (watch.data ?? []).filter((w) => !q || w.symbol.toLowerCase().includes(q.trim().toLowerCase()));
  return (
    <Popover open={open} onOpenChange={(o) => { setOpen(o); if (!o) setQ(""); }}>
      <PopoverTrigger asChild>
        <Button variant="outline" className="h-auto min-h-11 w-72 max-w-full justify-start gap-3 py-1.5 text-left" aria-label="Search instrument">
          <Search className="text-muted-foreground" />
          <span className="flex min-w-0 flex-1 flex-col">
            <span className="truncate text-lg font-semibold">{instrument?.symbol ?? "Search instrument…"}</span>
            {instrument && <span className="truncate text-xs text-muted-foreground">{instrument.venue} · {instrument.name}</span>}
          </span>
          <Kbd>/</Kbd>
        </Button>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-[420px] max-w-[90vw] p-0">
        <Command shouldFilter={false}>
          <CommandInput placeholder="Symbol or name…" value={q} onValueChange={setQ} />
          <CommandList>
            <CommandEmpty>{found.isFetching ? "Searching…" : "No instruments match."}</CommandEmpty>
            {watchRows.length > 0 && (
              <CommandGroup heading="Watchlist">
                {watchRows.map((w) => (
                  <CommandItem key={`w${w.instrument_id}`} value={`w${w.instrument_id}`}
                    onSelect={() => pick({ id: w.instrument_id, symbol: w.symbol, venue: w.venue, name: w.name })}>
                    {star(w.instrument_id)}
                    <span className="font-medium">{w.symbol}</span>
                    <span className="truncate text-muted-foreground">{w.name}</span>
                    <span className="ml-auto text-xs text-muted-foreground">{w.venue}</span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {rootHits.length > 0 && (
              <CommandGroup heading="Futures">
                {rootHits.map((r) => (
                  <CommandItem key={`r${r.root}`} value={`r${r.root}`} onSelect={() => pick(rootPick(r))}>
                    <span className="font-medium">{r.label}</span>
                    <span className="truncate text-muted-foreground">{r.name}</span>
                    <span className="ml-auto text-xs text-muted-foreground">{r.venue} · front month</span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {term && (found.data ?? []).length > 0 && (
              <CommandGroup heading="Instruments">
                {(found.data ?? []).map((r) => (
                  <CommandItem key={`i${r.id}`} value={`i${r.id}`}
                    onSelect={() => pick({ id: String(r.id), symbol: r.symbol, venue: r.venue, name: r.name })}>
                    {star(String(r.id))}
                    <span className="font-medium">{r.symbol}</span>
                    <span className="truncate text-muted-foreground">{r.name}</span>
                    <span className="ml-auto text-xs text-muted-foreground">{r.venue} · {r.instrument_class}</span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  );
}

/** "2 working orders →": this listing's unfinished orders, linked to Orders filtered to them. */
function WorkingOrders({ instrument }: { instrument: PickedInstrument }) {
  const live = useLive();
  // the chart's query: one shared fetch of the newest orders
  const orders = useQuery<BlotterRow[]>({
    queryKey: ["/orders", { limit: 200, scope: "chart" }],
    queryFn: () => api.get<BlotterRow[]>("/orders?limit=200"),
    refetchInterval: live ? false : 2000,
  });
  const n = workingCount(orders.data ?? [], Number(instrument.id), TERMINAL);
  if (n === 0) return null;
  return (
    <Link to={`/orders?status=open&q=${encodeURIComponent(instrument.symbol)}`} className="text-sm underline-offset-2 hover:underline">
      {n} working {n === 1 ? "order" : "orders"} →
    </Link>
  );
}

export type InstrumentQuote = { mark: MarkRow | null; loading: boolean; quote: HeaderQuote };

/** The picked instrument's quote as the header shows it (stream over /marks). Trade reads it too,
 *  so the Options tab finds the money at the same price the header shows. */
export function useInstrumentQuote(instrumentId: number | null, stream: StreamState): InstrumentQuote {
  const marks = useQuery<MarkRow[]>({
    queryKey: ["/marks", instrumentId === null ? [] : [String(instrumentId)]],
    queryFn: () => api.get<MarkRow[]>(`/marks?instrument_ids=${instrumentId}`),
    enabled: instrumentId !== null,
  });
  const mark = marks.data?.find((m) => m.instrument_id === instrumentId) ?? null;
  return { mark, loading: marks.isLoading, quote: headerQuote(mark, stream) };
}

/** The trade screen's header strip: the instrument search and the instrument's quote. */
export function InstrumentHeader({
  quote, stream, instrument, onPick,
}: {
  quote: InstrumentQuote;
  stream: StreamState;
  instrument: PickedInstrument | null;
  onPick: (i: PickedInstrument) => void;
}) {
  const q = quote.quote;
  return (
    <header className="flex flex-wrap items-center gap-x-7 gap-y-3 rounded-md border bg-card px-4 py-3">
      <InstrumentPicker instrument={instrument} onPick={onPick} />
      {instrument && (
        <>
          <div className="flex flex-col gap-0.5">
            <span className="num text-xl font-semibold">{q.last === null ? "—" : fmt(q.last)}</span>
            {q.changePct !== null && (
              <span className={`num text-xs ${q.changePct >= 0 ? "text-buy" : "text-sell"}`}>
                {q.changePct >= 0 ? "+" : ""}{q.changePct.toFixed(2)}% vs prev close
              </span>
            )}
          </div>
          <Stat label="Bid / Ask">{q.bid === null ? "—" : fmt(q.bid)} / {q.ask === null ? "—" : fmt(q.ask)}</Stat>
          <WorkingOrders instrument={instrument} />
          {!quote.loading && <PriceSource mark={quote.mark} stream={stream} />}
        </>
      )}
    </header>
  );
}
