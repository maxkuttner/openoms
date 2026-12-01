import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import type { TradeItem } from "../../marketStream";

const time = (ms: number) => new Date(ms).toLocaleTimeString(undefined, { hour12: false });

/** The last fills, newest first: price, size, time; colour is the aggressor side. */
export function TradesTape({ trades }: { trades: TradeItem[] }) {
  if (trades.length === 0) return <p className="p-3 text-xs text-muted-foreground">No trades from this source</p>;
  return (
    <Table className="text-xs">
      <TableHeader>
        <TableRow className="hover:bg-transparent">
          <TableHead className="h-6">Price</TableHead>
          <TableHead className="h-6 text-right">Size</TableHead>
          <TableHead className="h-6 text-right">Time</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {trades.map((t, i) => (
          <TableRow key={`${t.t}-${i}`} className="border-0 hover:bg-transparent">
            <TableCell className={cn("num py-0.5", t.side === "buy" && "text-buy", t.side === "sell" && "text-sell")}>{t.p}</TableCell>
            <TableCell className="num py-0.5 text-right">{t.s}</TableCell>
            <TableCell className="num py-0.5 text-right text-muted-foreground">{time(t.t)}</TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}
