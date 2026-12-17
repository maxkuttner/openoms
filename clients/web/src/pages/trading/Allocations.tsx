import { useQuery } from "@tanstack/react-query";
import { useSearchParams } from "react-router-dom";
import { Download } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { toast } from "sonner";
import { api, ApiError } from "../../api/client";
import { Notice, Spinner } from "../../components/common";
import { SideBadge } from "../../components/status";
import { numeric } from "../../components/trading/table";
import { formatFees } from "../../fees";
import {
  BLOCKS_PATH, csvPath, fmtNum, reportPath, reportRows, statusText, type BlockSummary, type Report,
} from "../../allocations";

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
  const rows = blocks.data ?? [];

  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-base font-semibold">Allocations</h2>
      {blocks.isError && <Notice title="Could not load the blocks.">{errText(blocks.error)}</Notice>}
      {blocks.isLoading ? <Spinner /> : (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Instrument</TableHead><TableHead>Side</TableHead><TableHead>Status</TableHead>
                <TableHead className="text-right">Filled</TableHead><TableHead className="text-right">Avg px</TableHead>
                <TableHead className="text-right">Portfolios</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((b) => (
                <TableRow key={b.order_id} data-state={b.order_id === orderId ? "selected" : undefined} className="cursor-pointer"
                  onClick={() => setParams({ order: b.order_id })}>
                  <TableCell>{b.symbol}</TableCell>
                  <TableCell><SideBadge side={b.side} /></TableCell>
                  <TableCell>{b.status}</TableCell>
                  <TableCell className={numeric}>{fmtNum(b.filled_qty)}</TableCell>
                  <TableCell className={numeric}>{b.avg_px != null ? fmtNum(b.avg_px) : "—"}</TableCell>
                  <TableCell className={numeric}>{b.children}</TableCell>
                </TableRow>
              ))}
              {rows.length === 0 && (
                <TableRow><TableCell colSpan={6} className="py-4 text-center text-muted-foreground">No block orders yet.</TableCell></TableRow>
              )}
            </TableBody>
          </Table>
        </div>
      )}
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
