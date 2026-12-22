import { useQuery } from "@tanstack/react-query";
import { useSearchParams } from "react-router-dom";
import { Download } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { toast } from "sonner";
import { api, ApiError } from "../../api/client";
import { Notice, Spinner } from "../../components/common";
import { ListView, type ListColumn } from "../../components/ListView";
import { Pill, SideBadge, type Tone } from "../../components/status";
import { numeric } from "../../components/trading/table";
import { formatFees } from "../../fees";
import {
  BLOCKS_PATH, csvPath, fmtNum, reportPath, reportRows, statusText, type BlockSummary, type Report,
} from "../../allocations";

const BLOCK_TONE: Record<string, Tone> = { done: "buy", failed: "sell", pending: "warn" };
const errText = (e: unknown) => (e instanceof ApiError ? `${e.status}: ${e.message}` : String(e));

/** Fetch the CSV and save it. A refusal shows as a message, nothing is saved. */
async function downloadCsv(orderId: string) {
  try {
    const url = URL.createObjectURL(await api.blob(csvPath(orderId)));
    const a = document.createElement("a");
    a.href = url;
    a.download = `allocation-report-${orderId}.csv`;
    a.click();
    URL.revokeObjectURL(url);
  } catch (e) {
    toast.error(`Could not download the report. ${errText(e)}`);
  }
}

/** The report of one block: a row per child, the total, fees that stayed on the block. */
export function ReportTable({ report }: { report: Report }) {
  const rows = reportRows(report);
  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-sm">
        <span className="font-semibold">{report.symbol}</span>
        <SideBadge side={report.side} />
        <span>Mode: {report.mode}</span>
        <span>Status: {statusText(report.status)}</span>
        <span className="num">Filled {fmtNum(report.filled_qty)}</span>
      </div>
      {report.status === "failed" && (
        <Notice title="Allocation failed">{report.reason ?? "No reason given."} Nothing was booked: the position stays on the block portfolio.</Notice>
      )}
      <div className="rounded-md border">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Portfolio</TableHead>
              <TableHead className="text-right">Planned</TableHead>
              <TableHead className="text-right">Allocated</TableHead>
              <TableHead className="text-right">Avg px</TableHead>
              <TableHead className="text-right">Notional</TableHead>
              <TableHead className="text-right">Fee share</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((r) => (
              <TableRow key={r.key} className={cn(r.total && "font-semibold")}>
                <TableCell>{r.label}</TableCell>
                <TableCell className={numeric}>{r.planned}</TableCell>
                <TableCell className={numeric}>{r.qty}</TableCell>
                <TableCell className={numeric}>{r.price}</TableCell>
                <TableCell className={numeric}>{r.notional}</TableCell>
                <TableCell className={numeric}>{r.fees}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <p className="text-xs text-muted-foreground">
        Fees not split (they stay on the block portfolio): <span className="num">{formatFees(report.unsplit_fees) || "none"}</span>
      </p>
    </div>
  );
}

/** Blocks the user can see, and the allocation report of the chosen one. */
export function AllocationsPage() {
  const [params, setParams] = useSearchParams();
  const orderId = params.get("order");
  const blocks = useQuery<BlockSummary[]>({
    queryKey: [BLOCKS_PATH],
    queryFn: () => api.get<BlockSummary[]>(BLOCKS_PATH),
    refetchInterval: 5000,
  });
  const report = useQuery<Report>({
    queryKey: [reportPath(orderId ?? ""), orderId],
    queryFn: () => api.get<Report>(reportPath(orderId!)),
    enabled: orderId !== null,
    refetchInterval: 5000,
  });
  const columns: ListColumn<BlockSummary>[] = [
    { id: "symbol", label: "Instrument", value: (b) => b.symbol, filter: "text" },
    { id: "side", label: "Side", value: (b) => b.side, filter: "list", cell: (b) => <SideBadge side={b.side} /> },
    { id: "status", label: "Status", value: (b) => b.status, filter: "list", cell: (b) => <Pill tone={BLOCK_TONE[b.status] ?? "muted"}>{b.status}</Pill> },
    { id: "filled", label: "Filled", value: (b) => b.filled_qty, align: "right", filter: "range", cell: (b) => fmtNum(b.filled_qty) },
    { id: "avg_px", label: "Avg px", value: (b) => b.avg_px ?? null, align: "right", filter: "range", cell: (b) => (b.avg_px != null ? fmtNum(b.avg_px) : "—") },
    { id: "children", label: "Portfolios", value: (b) => b.children, align: "right", filter: "range" },
  ];

  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-base font-semibold">Allocations</h2>
      {blocks.isError && <Notice title="Could not load the blocks.">{errText(blocks.error)}</Notice>}
      <ListView
        id="trade-allocations"
        rows={blocks.data}
        columns={columns}
        rowKey={(b) => b.order_id}
        noun={{ one: "block order", many: "block orders" }}
        search={(b) => b.symbol}
        searchPlaceholder="Search instrument…"
        onRowClick={(b) => setParams({ order: b.order_id })}
        selected={(b) => b.order_id === orderId}
        loading={blocks.isLoading}
        empty="No block orders yet."
      />
      {orderId && (
        <section className="flex flex-col gap-2 rounded-md border bg-card p-3">
          <div className="flex items-center justify-between">
            <h3 className="text-sm font-semibold">Allocation report</h3>
            <Button size="xs" variant="outline" onClick={() => void downloadCsv(orderId)}>
              <Download className="size-3.5" /> Download CSV
            </Button>
          </div>
          {report.isError && <Notice title="Could not load the report.">{errText(report.error)}</Notice>}
          {report.isLoading && <Spinner />}
          {report.data && <ReportTable report={report.data} />}
        </section>
      )}
    </div>
  );
}
