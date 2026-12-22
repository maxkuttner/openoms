import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Download } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";
import { api, ApiError } from "../../api/client";
import { Notice, Spinner } from "../../components/common";
import { downloadCsv } from "../../components/download";
import { Segmented, Select } from "../../components/form";
import { SideBadge } from "../../components/status";
import { ListView, type ListColumn } from "../../components/ListView";
import { useSession } from "../../shell/session";
import { fmtNum } from "../../allocations";
import { fmtLocal } from "../../tradeTimes";
import type { OrderTca, TcaRow } from "../../api/types";
import {
  GROUPS, benchmarkNote, bpsClass, bpsLabel, csvPath, groupLabel, measuredCell, reasonText, tcaPath, tcaRangeProblem, type TcaGroup, type TcaParams,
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
  const columns: ListColumn<TcaRow>[] = [
    { id: "currency", label: "Currency", value: (r) => r.currency, filter: "list" },
    {
      id: "group", label, value: (r) => groupLabel(r.group), filter: "text",
      cell: (r) => {
        const note = reasonText(r);
        return (
          <span className={cn(r.group == null && "text-muted-foreground")}>
            {groupLabel(r.group)}
            {note && <span className="ml-2 text-xs text-muted-foreground">{note}</span>}
          </span>
        );
      },
    },
    { id: "orders", label: "Orders", value: (r) => r.orders, filter: "range", align: "right" },
    {
      id: "arrival", label: "Arrival slippage", value: (r) => r.arrival_bps, filter: "range", align: "right",
      cell: (r) => <Bps bps={r.arrival_bps} count={measuredCell(r.arrival_bps, r.measured_arrival, r.orders).count} />,
    },
    {
      id: "vwap", label: "VWAP slippage", value: (r) => r.vwap_bps, filter: "range", align: "right",
      cell: (r) => <Bps bps={r.vwap_bps} count={measuredCell(r.vwap_bps, r.measured_vwap, r.orders).count} />,
    },
  ];
  return (
    <ListView
      id={`tca-${group}`}
      rows={rows}
      columns={columns}
      rowKey={(r) => `${r.currency}/${r.group ?? ""}`}
      noun={{ one: group, many: group === "strategy" ? "strategies" : "portfolios" }}
      search={(r) => `${r.currency} ${groupLabel(r.group)}`}
      searchPlaceholder={`Search ${label.toLowerCase()}…`}
      initialSort={{ id: "currency" }}
      empty="No measured orders in this range."
    />
  );
}

function OrdersTable({ rows }: { rows: OrderTca[] }) {
  const columns: ListColumn<OrderTca>[] = [
    {
      id: "order", label: "Order", value: (o) => o.symbol, filter: "text",
      cell: (o) => (
        <>
          {o.symbol}{o.strategy_code && <span className="ml-1 text-xs text-muted-foreground">{o.strategy_code}</span>}
          <span className="ml-2 text-xs text-muted-foreground">{fmtLocal(o.vwap_to)}</span>
        </>
      ),
    },
    { id: "portfolio", label: "Portfolio", value: (o) => o.portfolio_code, filter: "list" },
    { id: "side", label: "Side", value: (o) => o.side, filter: "list", cell: (o) => <SideBadge side={o.side} /> },
    { id: "filled", label: "Filled", value: (o) => o.filled_qty, filter: "range", align: "right", cell: (o) => fmtNum(o.filled_qty) },
    { id: "avg_px", label: "Avg px", value: (o) => o.avg_px, filter: "range", align: "right", cell: (o) => fmtNum(o.avg_px) },
    { id: "notional", label: "Notional", value: (o) => o.notional, filter: "range", align: "right", cell: (o) => `${fmtNum(o.notional)} ${o.currency}` },
    {
      id: "arrival", label: "Arrival slippage", value: (o) => o.slippage_arrival_bps, filter: "range", align: "right",
      cell: (o) => <Bps bps={o.slippage_arrival_bps} reason={benchmarkNote(o.arrival_reason)} />,
    },
    {
      id: "vwap", label: "VWAP slippage", value: (o) => o.slippage_vwap_bps, filter: "range", align: "right",
      cell: (o) => <Bps bps={o.slippage_vwap_bps} reason={benchmarkNote(o.vwap_reason)} />,
    },
  ];
  return (
    <ListView
      id="tca-orders"
      rows={rows}
      columns={columns}
      rowKey={(o) => o.order_id}
      noun={{ one: "order", many: "orders" }}
      search={(o) => `${o.symbol} ${o.strategy_code ?? ""} ${o.portfolio_code}`}
      searchPlaceholder="Search symbol, strategy or portfolio…"
      initialSort={{ id: "order" }}
      empty="No measured orders in this range."
    />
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
        <h2 className="mr-2 text-base font-semibold">Execution quality</h2>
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
      {problem && <Notice tone="warning">{problem}</Notice>}
      {q.isError && <Notice title="Could not load the report.">{errText(q.error)}</Notice>}
      {q.isLoading && <Spinner />}
      {problem === null && q.data && (group === "order" ? <OrdersTable rows={q.data as OrderTca[]} /> : (
        <SummaryTable rows={q.data as TcaRow[]} group={group} />
      ))}
    </div>
  );
}
