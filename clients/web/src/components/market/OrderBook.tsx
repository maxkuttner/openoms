import { useRef, useState } from "react";
import { Link } from "react-router-dom";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Badge } from "@/components/ui/badge";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { decimals, groupBook, groupSteps, inferTick, latchTick, type GroupedLevel } from "../../bookGrouping";
import type { LiveBook, StreamState } from "../../marketStream";

const fmt = (n: number, d: number) => n.toLocaleString(undefined, { minimumFractionDigits: d, maximumFractionDigits: d });
const places = (step: number) => Math.min(8, decimals(step));

/** Where the status note points: the Data feeds admin page. */
export function StatusNote({ note }: { note: string | null | undefined }) {
  if (!note) return null;
  return (
    <p className="rounded-md border border-warn px-3 py-2 text-sm text-warn">
      {note} <Link to="/admin/data-feeds" className="underline">Data feeds</Link>
    </p>
  );
}

function Rows({ rows, side, digits, max, sizeDigits }: { rows: GroupedLevel[]; side: "bid" | "ask"; digits: number; max: number; sizeDigits: number }) {
  return rows.map((r) => (
    <TableRow key={`${side}${r.price}`} className="relative border-0 hover:bg-transparent">
      <TableCell className={cn("num py-0.5", side === "bid" ? "text-buy" : "text-sell")}>
        <span aria-hidden className={cn("pointer-events-none absolute inset-y-0 right-0", side === "bid" ? "bg-buy/15" : "bg-sell/15")}
          style={{ width: `${max > 0 ? Math.min(100, (r.total / max) * 100) : 0}%` }} />
        <span className="relative">{fmt(r.price, digits)}</span>
      </TableCell>
      <TableCell className="num relative py-0.5 text-right">{fmt(r.size, sizeDigits)}</TableCell>
      <TableCell className="num relative py-0.5 text-right text-muted-foreground">{fmt(r.total, sizeDigits)}</TableCell>
    </TableRow>
  ));
}

export type BookView = { step: number; setStep: (s: number) => void; side: "base" | "quote"; setSide: (s: "base" | "quote") => void; steps: number[]; base: number };

/** Grouping state for one listing; lives above the tabs so it survives switching to Trades.
 *  The base tick is latched per listing (finest seen), and the chosen step resets with the listing. */
export function useBookView(instrumentId: number | null, book: LiveBook | null, tick?: number): BookView {
  const [chosen, setChosen] = useState<{ id: number | null; step: number | null }>({ id: null, step: null });
  const [side, setSide] = useState<"base" | "quote">("base");
  const latch = useRef<{ id: number | null; tick: number | null }>({ id: null, tick: null });
  if (latch.current.id !== instrumentId) latch.current = { id: instrumentId, tick: null };
  if (tick && tick > 0) latch.current.tick = tick;
  else if (book && (book.bids.length || book.asks.length)) latch.current.tick = latchTick(latch.current.tick, inferTick(book));
  const base = latch.current.tick ?? 0.01;
  const steps = groupSteps(base);
  const picked = chosen.id === instrumentId ? chosen.step : null;
  const step = picked !== null && steps.includes(picked) ? picked : steps[0];
  return { step, setStep: (s) => setChosen({ id: instrumentId, step: s }), side, setSide, steps, base };
}

/** Price ladder from the live book: grouping, base/quote sizes, cumulative depth bars, spread. */
export function OrderBook({ stream, view }: { stream: StreamState; view: BookView }) {
  const book = stream.book;
  const { step: active, steps, side } = view;
  const g = book ? groupBook(book, active, side) : null;
  const max = g ? Math.max(g.bids[g.bids.length - 1]?.total ?? 0, g.asks[g.asks.length - 1]?.total ?? 0) : 0;
  const digits = places(active);
  const sizeDigits = side === "quote" ? 2 : 4;

  return (
    <section aria-label="Order book" className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        <Select value={String(active)} onValueChange={(v) => view.setStep(Number(v))}>
          <SelectTrigger size="sm" className="w-24" aria-label="Group by"><SelectValue /></SelectTrigger>
          <SelectContent>{steps.map((s) => <SelectItem key={s} value={String(s)}>{s}</SelectItem>)}</SelectContent>
        </Select>
        <ToggleGroup type="single" variant="outline" size="sm" value={side} onValueChange={(v) => v && view.setSide(v as "base" | "quote")}>
          <ToggleGroupItem value="base" aria-label="Size in base">Base</ToggleGroupItem>
          <ToggleGroupItem value="quote" aria-label="Size in quote">Quote</ToggleGroupItem>
        </ToggleGroup>
        {book?.delayed && <Badge variant="outline" className="border-warn text-warn">Delayed</Badge>}
        {book?.topOnly && <Badge variant="outline">top of book only</Badge>}
      </div>
      {g && (
        <Table className="text-xs">
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className="h-6">Price</TableHead>
              <TableHead className="h-6 text-right">Size</TableHead>
              <TableHead className="h-6 text-right">Total</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            <Rows rows={[...g.asks].reverse()} side="ask" digits={digits} max={max} sizeDigits={sizeDigits} />
            <TableRow className="hover:bg-transparent">
              <TableCell colSpan={3} className="py-1.5 text-muted-foreground">
                spread <span className="num">{g.spread === null ? "—" : fmt(g.spread, Math.max(digits, places(view.base)))}</span>
                {g.spreadPct !== null && <span className="num"> ({g.spreadPct.toFixed(3)}%)</span>}
              </TableCell>
            </TableRow>
            <Rows rows={g.bids} side="bid" digits={digits} max={max} sizeDigits={sizeDigits} />
          </TableBody>
        </Table>
      )}
    </section>
  );
}
