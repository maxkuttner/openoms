import { useState } from "react";
import { Link } from "react-router-dom";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Badge } from "@/components/ui/badge";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { cn } from "@/lib/utils";
import { groupBook, groupSteps, inferTick, type GroupedLevel } from "../../bookGrouping";
import type { StreamState } from "../../marketStream";

const fmt = (n: number, d: number) => n.toLocaleString(undefined, { minimumFractionDigits: d, maximumFractionDigits: d });
const places = (step: number) => Math.min(8, (String(step).split(".")[1] ?? "").length);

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

/** Price ladder from the live book: grouping, base/quote sizes, cumulative depth bars, spread. */
export function OrderBook({ stream, tick }: { stream: StreamState; tick?: number }) {
  const book = stream.book;
  const base = tick && tick > 0 ? tick : book ? inferTick(book) : 0.01;
  const steps = groupSteps(base);
  const [step, setStep] = useState<number | null>(null);
  const [side, setSide] = useState<"base" | "quote">("base");
  const active = step !== null && steps.includes(step) ? step : steps[0];
  const g = book ? groupBook(book, active, side) : null;
  const max = g ? Math.max(g.bids[g.bids.length - 1]?.total ?? 0, g.asks[g.asks.length - 1]?.total ?? 0) : 0;
  const digits = places(active);
  const sizeDigits = side === "quote" ? 2 : 4;

  return (
    <section aria-label="Order book" className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        <Select value={String(active)} onValueChange={(v) => setStep(Number(v))}>
          <SelectTrigger size="sm" className="w-24" aria-label="Group by"><SelectValue /></SelectTrigger>
          <SelectContent>{steps.map((s) => <SelectItem key={s} value={String(s)}>{s}</SelectItem>)}</SelectContent>
        </Select>
        <ToggleGroup type="single" variant="outline" size="sm" value={side} onValueChange={(v) => v && setSide(v as "base" | "quote")}>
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
                spread <span className="num">{g.spread === null ? "—" : fmt(g.spread, Math.max(digits, places(inferTick(book!))))}</span>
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
