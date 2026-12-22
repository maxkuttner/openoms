import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Textarea } from "@/components/ui/textarea";
import type { Me } from "../../access";
import { api, ApiError } from "../../api/client";
import { useApiMutation } from "../../api/hooks";
import { Notice } from "../../components/common";
import { ListView, type ListColumn, type RowAction } from "../../components/ListView";
import { SideBadge } from "../../components/status";
import { approvePath, canApprove, expiresIn, outcomeText, rejectBody, rejectPath, type PendingOrder } from "../../approvals";

const KEY = "/approvals";
const errText = (e: unknown) => (e instanceof ApiError ? `${e.status}: ${e.message}` : String(e));

/** Held orders waiting for a decision. An approver sees the portfolios they may approve on; others see an empty list. */
export function ApprovalsPage({ me }: { me: Me }) {
  const list = useQuery<PendingOrder[]>({
    queryKey: [KEY],
    queryFn: () => api.get<PendingOrder[]>(KEY),
    refetchInterval: 5000,
  });
  // Tick so the expiry text counts down between polls.
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), 15_000);
    return () => clearInterval(t);
  }, []);
  const [rejecting, setRejecting] = useState<PendingOrder | null>(null);
  const [reason, setReason] = useState("");
  const [error, setError] = useState<string | null>(null);

  const approve = useApiMutation(
    (o: PendingOrder) => api.post<{ outcome: string; detail?: unknown }>(approvePath(o.order_id), undefined),
    {
      invalidate: [KEY, "/orders"], success: "Approval sent",
      onDone: (r) => toast(outcomeText(r as { outcome: string; detail?: unknown })),
    },
  );
  const reject = useApiMutation(
    (v: { order: PendingOrder; body: { reason: string } }) => api.post(rejectPath(v.order.order_id), v.body),
    {
      invalidate: [KEY, "/orders"], success: "Order rejected",
      onDone: () => setRejecting(null),
      onError: (e) => setError(errText(e)),
    },
  );
  const body = rejectBody(reason);
  const portfolio = (id: string) => me.portfolios.find((p) => p.portfolio_id === id)?.code ?? id;
  const columns: ListColumn<PendingOrder>[] = [
    { id: "portfolio", label: "Portfolio", value: (o) => portfolio(o.portfolio_id), filter: "list" },
    { id: "instrument", label: "Instrument", value: (o) => o.instrument_symbol, filter: "text" },
    { id: "side", label: "Side", value: (o) => o.side, filter: "list", cell: (o) => <SideBadge side={o.side} /> },
    { id: "qty", label: "Qty", value: (o) => o.quantity, align: "right", filter: "range" },
    { id: "notional", label: "Notional", value: (o) => o.notional ?? null, align: "right", filter: "range", cell: (o) => (o.notional != null ? o.notional.toLocaleString() : "—") },
    { id: "reason", label: "Reason", value: (o) => o.reason, filter: "text", cell: (o) => <span title={o.reason} className="block max-w-64 truncate">{o.reason}</span> },
    { id: "submitted_by", label: "Submitted by", value: (o) => o.submitted_by, filter: "list" },
    { id: "expires", label: "Expires in", value: (o) => o.expires_at ?? null, cell: (o) => <span className="num">{expiresIn(o, now)}</span> },
  ];
  const actions: RowAction<PendingOrder>[] = [
    {
      label: (o) => (canApprove(o, me) ? "Approve" : "Approve (you submitted this order)"),
      disabled: (o) => !canApprove(o, me) || approve.isPending,
      onSelect: (o) => approve.mutate(o),
    },
    {
      label: "Reject", destructive: true, disabled: (o) => !canApprove(o, me),
      onSelect: (o) => { setError(null); setReason(""); setRejecting(o); },
    },
  ];

  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-base font-semibold">Approvals</h2>
      {list.isError && <Notice title="Could not load the approvals queue.">{errText(list.error)}</Notice>}
      <ListView
        id="trade-approvals"
        rows={list.data}
        columns={columns}
        rowKey={(o) => o.order_id}
        noun={{ one: "held order", many: "held orders" }}
        search={(o) => `${portfolio(o.portfolio_id)} ${o.instrument_symbol} ${o.submitted_by} ${o.reason}`}
        searchPlaceholder="Search portfolio, instrument, reason…"
        actions={actions}
        loading={list.isLoading}
        empty="No orders wait for approval. Held orders show here only on portfolios where you may approve."
      />
      <Dialog open={!!rejecting} onOpenChange={(o) => { if (!o) setRejecting(null); }}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader><DialogTitle>Reject order</DialogTitle></DialogHeader>
          <form
            onSubmit={(e) => { e.preventDefault(); if (rejecting && body) reject.mutate({ order: rejecting, body }); }}
            className="flex flex-col gap-3"
          >
            <p className="text-sm text-muted-foreground">The order is canceled with this reason. The submitter sees it.</p>
            <Textarea aria-label="Reason" placeholder="Reason" value={reason} onChange={(e) => setReason(e.currentTarget.value)} />
            {error && <Notice>{error}</Notice>}
            <DialogFooter>
              <Button type="button" variant="ghost" onClick={() => setRejecting(null)}>Cancel</Button>
              <Button type="submit" variant="destructive" disabled={!body || reject.isPending}>Reject</Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
