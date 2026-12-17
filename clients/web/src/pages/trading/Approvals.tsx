import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import type { Me } from "../../access";
import { api, ApiError } from "../../api/client";
import { useApiMutation } from "../../api/hooks";
import { Notice, Spinner } from "../../components/common";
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
  const rows = list.data ?? [];

  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-base font-semibold">Approvals</h2>
      {list.isError && <Notice title="Could not load the approvals queue.">{errText(list.error)}</Notice>}
      {list.isLoading ? <Spinner /> : (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Portfolio</TableHead><TableHead>Instrument</TableHead><TableHead>Side</TableHead>
                <TableHead className="text-right">Qty</TableHead><TableHead className="text-right">Notional</TableHead>
                <TableHead>Reason</TableHead><TableHead>Submitted by</TableHead><TableHead>Expires in</TableHead><TableHead />
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((o) => {
                const own = !canApprove(o, me);
                return (
                  <TableRow key={o.order_id}>
                    <TableCell>{portfolio(o.portfolio_id)}</TableCell>
                    <TableCell className="num">{o.instrument_symbol}</TableCell>
                    <TableCell><SideBadge side={o.side} /></TableCell>
                    <TableCell className="num text-right">{o.quantity}</TableCell>
                    <TableCell className="num text-right">{o.notional != null ? o.notional.toLocaleString() : "—"}</TableCell>
                    <TableCell className="max-w-64 whitespace-normal">{o.reason}</TableCell>
                    <TableCell>{o.submitted_by}</TableCell>
                    <TableCell className="num">{expiresIn(o, now)}</TableCell>
                    <TableCell>
                      <div className="flex justify-end gap-1.5">
                        {own ? (
                          <Tooltip>
                            <TooltipTrigger asChild>
                              <span><Button size="xs" disabled>Approve</Button></span>
                            </TooltipTrigger>
                            <TooltipContent>You submitted this order. Another approver must decide.</TooltipContent>
                          </Tooltip>
                        ) : (
                          <Button size="xs" disabled={approve.isPending} onClick={() => approve.mutate(o)}>Approve</Button>
                        )}
                        <Button size="xs" variant="destructive" disabled={own}
                          onClick={() => { setError(null); setReason(""); setRejecting(o); }}>Reject</Button>
                      </div>
                    </TableCell>
                  </TableRow>
                );
              })}
              {rows.length === 0 && (
                <TableRow>
                  <TableCell colSpan={9} className="py-4 text-center text-muted-foreground">
                    No orders wait for approval. Held orders show here only on portfolios where you may approve.
                  </TableCell>
                </TableRow>
              )}
            </TableBody>
          </Table>
        </div>
      )}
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
