import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Download } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { api, ApiError } from "../../api/client";
import { Notice, Spinner } from "../../components/common";
import { downloadCsv } from "../../components/download";
import { Segmented, Select } from "../../components/form";
import { SideBadge } from "../../components/status";
import { numeric } from "../../components/trading/table";
import { useSession } from "../../shell/session";
import { fmtNum } from "../../allocations";
import { fmtLocal } from "../../tradeTimes";
import type { OrderTca, TcaRow } from "../../api/types";
import {
  GROUPS, benchmarkNote, bpsClass, bpsLabel, csvPath, groupLabel, groupRows, measuredCell, reasonText, tcaPath, tcaRangeProblem, type TcaGroup, type TcaParams,
} from "../../tca";

const errText = (e: unknown) => (e instanceof ApiError ? `${e.status}: ${e.message}` : String(e));
const day = (ms: number) => new Date(ms).toISOString().slice(0, 10);

/** A slippage number with its colour, or the reason it is missing. */
function Bps({ bps, reason, count }: { bps?: number | null; reason?: string; count?: string }) {
  return (
    <>
      {bpsLabel(bps) ? <span className={bpsClass(bps)}>{bpsLabel(bps)}</span> : <span className="text-muted-foreground">—{reason && ` ${reason}`}</span>}
      {count && <span className="ml-1 text-xs text-muted-foreground">({count})</span>}
    </>
  );
}

function SummaryTable({ rows, group }: { rows: TcaRow[]; group: TcaGroup }) {
  const label = group === "strategy" ? "Strategy" : "Portfolio";
  return (
    <div className="flex flex-col gap-3">
      {groupRows(rows).map(({ currency, rows }) => (
        <div key={currency} className="rounded-md border">
          <div className="border-b px-3 py-1.5 text-xs font-semibold text-muted-foreground">{currency}</div>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{label}</TableHead>
                <TableHead className="text-right">Orders</TableHead>
                <TableHead className="text-right">Arrival slippage</TableHead>
                <TableHead className="text-right">VWAP slippage</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((r) => {
                const a = measuredCell(r.arrival_bps, r.measured_arrival, r.orders);
                const v = measuredCell(r.vwap_bps, r.measured_vwap, r.orders);
                const note = reasonText(r);
                return (
                  <TableRow key={r.group ?? "none"}>
                    <TableCell className={cn(r.group == null && "text-muted-foreground")}>
                      {groupLabel(r.group)}
                      {note && <div className="text-xs text-muted-foreground">{note}</div>}
                    </TableCell>
                    <TableCell className={numeric}>{r.orders}</TableCell>
                    <TableCell className={numeric}><Bps bps={r.arrival_bps} count={a.count} /></TableCell>
                    <TableCell className={numeric}><Bps bps={r.vwap_bps} count={v.count} /></TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </div>
      ))}
    </div>
  );
}

function OrdersTable({ rows }: { rows: OrderTca[] }) {
  return (
    <div className="rounded-md border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Order</TableHead><TableHead>Portfolio</TableHead><TableHead>Side</TableHead>
            <TableHead className="text-right">Filled</TableHead><TableHead className="text-right">Avg px</TableHead>
            <TableHead className="text-right">Notional</TableHead>
            <TableHead className="text-right">Arrival slippage</TableHead><TableHead className="text-right">VWAP slippage</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.map((o) => (
            <TableRow key={o.order_id}>
              <TableCell>{o.symbol}{o.strategy_code && <span className="ml-1 text-xs text-muted-foreground">{o.strategy_code}</span>}<div className="text-xs text-muted-foreground">{fmtLocal(o.vwap_to)}</div></TableCell>
              <TableCell>{o.portfolio_code}</TableCell>
              <TableCell><SideBadge side={o.side} /></TableCell>
              <TableCell className={numeric}>{fmtNum(o.filled_qty)}</TableCell>
              <TableCell className={numeric}>{fmtNum(o.avg_px)}</TableCell>
              <TableCell className={numeric}>{fmtNum(o.notional)} {o.currency}</TableCell>
              <TableCell className={numeric}><Bps bps={o.slippage_arrival_bps} reason={benchmarkNote(o.arrival_reason)} /></TableCell>
              <TableCell className={numeric}><Bps bps={o.slippage_vwap_bps} reason={benchmarkNote(o.vwap_reason)} /></TableCell>
            </TableRow>
          ))}
          {rows.length === 0 && <TableRow><TableCell colSpan={8} className="py-4 text-center text-muted-foreground">No measured orders in this range.</TableCell></TableRow>}
        </TableBody>
      </Table>
    </div>
  );
}

/** Slippage of the orders the user can view, grouped by strategy, portfolio or order. */
export function TcaPage() {
  const { me } = useSession();
  const [from, setFrom] = useState(() => day(Date.now() - 30 * 86_400_000));
  const [to, setTo] = useState(() => day(Date.now()));
  const [portfolioId, setPortfolioId] = useState<string | null>(null);
  const [group, setGroup] = useState<TcaGroup>("strategy");
  const params: TcaParams = { from, to, portfolioId, group };
  const path = tcaPath(params);
  const problem = tcaRangeProblem(from, to);
  const q = useQuery<TcaRow[] | OrderTca[]>({ queryKey: [path], queryFn: () => api.get<TcaRow[] | OrderTca[]>(path), enabled: problem === null });
  const portfolios = me.portfolios.filter((p) => p.can_view).map((p) => ({ value: p.portfolio_id, label: p.code }));

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-end gap-3">
        <h2 className="mr-2 text-sm font-semibold">Execution quality</h2>
        <label className="flex flex-col gap-1 text-xs text-muted-foreground">From (UTC)
          <Input type="date" className="h-8 w-40" value={from} onChange={(e) => setFrom(e.currentTarget.value)} />
        </label>
        <label className="flex flex-col gap-1 text-xs text-muted-foreground">To (UTC)
          <Input type="date" className="h-8 w-40" value={to} onChange={(e) => setTo(e.currentTarget.value)} />
        </label>
        <div className="w-44">
          <Select data={portfolios} value={portfolioId} onChange={setPortfolioId} clearable placeholder="All portfolios" />
        </div>
        <div className="w-60"><Segmented data={GROUPS} value={group} onChange={setGroup} /></div>
        <Button size="xs" variant="outline" disabled={problem !== null} onClick={() => void downloadCsv(csvPath(params), `tca-${group}.csv`)}>
          <Download className="size-3.5" /> Download CSV
        </Button>
      </div>
      <p className="text-xs text-muted-foreground">
        Slippage in bps against the arrival price and the VWAP of the order window. Positive is a cost. Orders are counted by the UTC day of their window.
        Currencies are never added together. The small count is measured orders / all orders.
      </p>
      {problem && <Notice tone="warning">{problem}</Notice>}
      {q.isError && <Notice title="Could not load the report.">{errText(q.error)}</Notice>}
      {q.isLoading && <Spinner />}
      {problem === null && q.data && (group === "order" ? <OrdersTable rows={q.data as OrderTca[]} /> : (
        (q.data as TcaRow[]).length === 0
          ? <Notice tone="info">No measured orders in this range.</Notice>
          : <SummaryTable rows={q.data as TcaRow[]} group={group} />
      ))}
    </div>
  );
}
