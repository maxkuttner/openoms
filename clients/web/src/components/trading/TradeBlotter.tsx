import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { toast } from "sonner";
import { Link } from "react-router-dom";
import { ChevronDown, ChevronRight } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Progress } from "@/components/ui/progress";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { PortfolioPicker } from "../PortfolioPicker";
import { Notice, Spinner } from "../common";
import { OrderStatus, Pill, SideBadge, ORDER_STATUS_TONE } from "../status";
import { cn } from "@/lib/utils";
import { api, ApiError } from "../../api/client";
import { useLive } from "../../api/liveUpdates";
import { numeric } from "./table";
import { OrderTimeline } from "../OrderTimeline";
import type { Cell } from "../../tradeTimes";
import { fmtLocal, placedCell, tradeTimeCell } from "../../tradeTimes";
import { formatFees } from "../../fees";
import { TERMINAL, filterOrders, type StatusFilter } from "../../orders";
import type { BlotterRow } from "../../api/types";
import type { PendingOrder } from "../../approvals";
import { hasGrant } from "../../accessGrants";
import { useSession } from "../../shell/session";
import type { GrantedPortfolio } from "../../access";
import { benchmarkNote, bpsClass, bpsLabel, orderTcaPath, orderTcaView } from "../../tca";
import type { OrderTca, TcaPending } from "../../api/types";
import { curveNote, durationLabel, groupChildren, parentStatusLabel, progressLabel, slippageLabel } from "../../algos";
import {
  allocationsPath, fmtNum, reportHref, type Allocation,
} from "../../allocations";

// Statuses the OMS will never move on from. Mirrors the terminal check in
// POST /orders/cancel (src/handlers.rs) — an order in one of these states is
// done, one way or another.
// (TERMINAL lives in src/orders.ts so the Orders page filters by the same set.)

// How many orders to ask for. The server defaults to 100 and clamps to 1..500
// (list_orders in src/handlers.rs); asking explicitly means the window is a
// decision made here rather than a default that silently truncates the blotter.
const BLOTTER_LIMIT = 200;

// GET /orders/{id}, of which only the status is used here. Mirrors
// OrderAggregateState in src/domain/orders/state.rs.
type OrderState = { order_id: string; status: string };

function notifyError(err: unknown) {
  const message = err instanceof ApiError ? `${err.status}: ${err.message}` : String(err);
  toast.error(message);
}

function TipText({ cell }: { cell: Cell }) {
  if (!cell.tooltip) return <>{cell.text}</>;
  return (
    <Tooltip>
      <TooltipTrigger asChild><span>{cell.text}</span></TooltipTrigger>
      <TooltipContent>{cell.tooltip}</TooltipContent>
    </Tooltip>
  );
}

/** The status pill. A running algo parent is "working", not "armed". */
function AlgoStatus({ row }: { row: BlotterRow }) {
  const label = parentStatusLabel(row.status, row.algo);
  if (label === row.status) return <OrderStatus status={row.status} />;
  return <Pill tone="info">{label}</Pill>;
}

/** The algo block of the detail sheet. */
function AlgoDetail({ row }: { row: BlotterRow }) {
  const a = row.algo!;
  const items: [string, string][] = [
    ["Kind", a.kind.toUpperCase() + (a.participation ? ` · ${+(a.participation * 100).toPrecision(6)} %` : "")],
    ["State", a.state],
    ["Window", `${fmtLocal(a.start_at)} to ${fmtLocal(a.end_at)}`],
    ["Slice interval", durationLabel(a.slice_secs)],
    ["Slices sent", String(a.slices_sent)],
    ["Progress", progressLabel(a, row.original_qty)],
    ["Working", String(a.working_qty)],
    ["Avg px", a.avg_px != null ? String(a.avg_px) : "—"],
    ["Arrival px", String(a.arrival_px)],
    ["Slippage", slippageLabel(a.slippage_bps) || "—"],
    ["At the end", a.complete_at_end ? "Send the rest as one market order" : "Leave the rest unfilled"],
  ];
  return (
    <div className="mb-4 flex flex-col gap-2">
      <span className="text-sm font-semibold">Algo order</span>
      <Progress value={Math.min(100, a.progress * 100)} aria-label="Algo progress" />
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
        {items.map(([k, v]) => (
          <div key={k} className="contents"><dt className="text-muted-foreground">{k}</dt><dd className="num">{v}</dd></div>
        ))}
      </dl>
      {a.reason && <Notice tone="info">{a.reason}</Notice>}
      {a.kind === "vwap" && a.curve_source && <p className="text-xs text-muted-foreground">{curveNote(a.curve_source)}</p>}
      <p className="text-xs text-muted-foreground">Cancel on this order cancels its child orders too. Slippage is against the arrival price; positive is a cost.</p>
    </div>
  );
}

/** Slippage of one filled order against its arrival price and the VWAP, or why there is none. */
function ExecutionQuality({ orderId }: { orderId: string }) {
  const q = useQuery<OrderTca | TcaPending>({
    queryKey: [orderTcaPath(orderId)],
    queryFn: () => api.get<OrderTca | TcaPending>(orderTcaPath(orderId)),
    // A pending order is measured later by the sweep.
    refetchInterval: (query) => (query.state.data && "status" in query.state.data && query.state.data.status === "pending" ? 30_000 : false),
  });
  const view = q.data ? orderTcaView(q.data) : null;
  const body = () => {
    if (q.isError) return <p className="text-sm text-muted-foreground">Could not load the execution quality.</p>;
    if (!view) return <Spinner />;
    if (view.kind === "pending") return <p className="text-sm text-muted-foreground">Not measured yet. It is measured some minutes after the order ends.</p>;
    if (view.kind === "not_measured") return <p className="text-sm text-muted-foreground">Not measured: {view.reason}.</p>;
    const t = view.tca;
    const items: [string, React.ReactNode][] = [
      ["Arrival px", t.arrival_px != null ? `${t.arrival_px}${t.arrival_at ? ` at ${fmtLocal(t.arrival_at)}` : ""}` : "—"],
      ["Arrival slippage", bpsLabel(t.slippage_arrival_bps) ? <span className={bpsClass(t.slippage_arrival_bps)}>{bpsLabel(t.slippage_arrival_bps)}</span> : `— ${benchmarkNote(t.arrival_reason)}`],
      ["VWAP", t.vwap_px != null ? `${t.vwap_px} (${t.vwap_bars} bars)` : `— (${t.vwap_bars} bars)`],
      ["VWAP slippage", bpsLabel(t.slippage_vwap_bps) ? <span className={bpsClass(t.slippage_vwap_bps)}>{bpsLabel(t.slippage_vwap_bps)}</span> : `— ${benchmarkNote(t.vwap_reason)}`],
    ];
    return (
      <>
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
          {items.map(([k, v]) => (
            <div key={k} className="contents"><dt className="text-muted-foreground">{k}</dt><dd className="num">{v}</dd></div>
          ))}
        </dl>
        <p className="text-xs text-muted-foreground">Positive is a cost. Window {fmtLocal(t.vwap_from)} to {fmtLocal(t.vwap_to)}.</p>
      </>
    );
  };
  return (
    <div className="mb-4 flex flex-col gap-2">
      <span className="text-sm font-semibold">Execution quality</span>
      {body()}
    </div>
  );
}

export function TradeBlotter({
  portfolios,
  followOrderId = null,
  statusFilter = "all",
  query = "",
  portfolioId: controlledId,
  onPortfolioChange,
}: {
  /** Orders page: the page owns the portfolio picker; the blotter shows none. */
  portfolioId?: string | null;
  onPortfolioChange?: (id: string | null) => void;
  portfolios: GrantedPortfolio[];
  /** Orders page only: which status bucket and text to show; the blotter's fetch is unchanged. */
  statusFilter?: StatusFilter;
  query?: string;
  // The order the ticket just submitted, if any. GET /orders is scoped
  // server-side to can_view grants, so the same permission that decides which
  // rows come back decides which portfolios can be picked — Positions uses
  // can_view for exactly this reason, and the two must not disagree.
  followOrderId?: string | null;
}) {
  const { me } = useSession();
  const mayCancelAny = hasGrant(me, "cancel_any");
  const viewable = portfolios.filter((p) => p.can_view);
  const [ownId, setOwnId] = useState<string | null>(null);
  const controlled = onPortfolioChange !== undefined;
  const portfolioId = controlled ? (controlledId ?? null) : ownId;
  const setPortfolioId = controlled ? onPortfolioChange : setOwnId;
  const [selectedRow, setSelected] = useState<BlotterRow | null>(null);
  // Algo parents whose children are shown.
  const [open, setOpen] = useState<Set<string>>(new Set());
  const toggle = (id: string) => setOpen((s) => { const n = new Set(s); if (!n.delete(id)) n.add(id); return n; });

  // POST /orders/cancel answers 202 when the cancel was FORWARDED to the broker
  // and is still working, and 204 only when it is already done. The execution
  // stream finalises OrderCanceled on broker confirmation — that asymmetry is
  // what fixed the fill-versus-cancel race, so the UI must not flatten it back
  // out by claiming the order is cancelled the moment the request returns.
  // A row stays "cancelling…" until the polled order's OWN status reaches a
  // terminal state (which may be `filled`, not `canceled` — the cancel lost
  // the race, and that is exactly the case this exists for).
  const [cancelling, setCancelling] = useState<Set<string>>(new Set());

  // Filtering and limiting happen SERVER-side. Fetching an unparameterised
  // /orders and filtering in the browser meant the server's own default window
  // (LIMIT 100 ORDER BY created_at DESC) silently hid everything older, and
  // picking a portfolio could show "No orders" while that portfolio had plenty
  // — just none inside the newest hundred rows across all portfolios.
  const live = useLive();
  const orders = useQuery<BlotterRow[]>({
    queryKey: ["/orders", { portfolioId, limit: BLOTTER_LIMIT }],
    queryFn: () => {
      const params = new URLSearchParams({ limit: String(BLOTTER_LIMIT) });
      if (portfolioId) params.set("portfolio_id", portfolioId);
      return api.get<BlotterRow[]>(`/orders?${params.toString()}`);
    },
    refetchInterval: live ? false : 2000,
  });

  // The open sheet follows the polled row, so progress and state stay current.
  const selected = (selectedRow && orders.data?.find((r) => r.order_id === selectedRow.order_id)) || selectedRow;

  // The order the ticket just sent, watched on its own until it leaves
  // `submitted` — the spec's "after submission" behaviour. The submit response
  // is empty (204), so the only way to learn what became of the order is to
  // fetch it; an order that never leaves `submitted` is precisely the
  // recorded-but-not-routed case the 502/503 toasts warn about, and this is
  // where a trader sees it rather than being told.
  const followed = useQuery<OrderState>({
    queryKey: ["/orders", followOrderId, "state"],
    queryFn: () => api.get<OrderState>(`/orders/${followOrderId}`),
    enabled: followOrderId !== null,
    // Stop polling once it has moved: there is nothing further to learn. While
    // live, the orders notice refreshes it instead.
    refetchInterval: (query) =>
      live || (query.state.data && query.state.data.status !== "submitted") ? false : 2000,
  });
  const followedStatus = followOrderId ? followed.data?.status ?? null : null;

  // Drop an order from `cancelling` once its own polled status says it's done —
  // never on the strength of the POST response alone.
  useEffect(() => {
    if (!orders.data) return;
    setCancelling((current) => {
      if (current.size === 0) return current;
      let next: Set<string> | null = null;
      for (const row of orders.data!) {
        if (current.has(row.order_id) && TERMINAL.has(row.status)) {
          if (!next) next = new Set(current);
          next.delete(row.order_id);
        }
      }
      return next ?? current;
    });
  }, [orders.data]);

  async function cancel(orderId: string, algoParent = false) {
    setCancelling((s) => new Set(s).add(orderId));
    try {
      const answer = await api.post<{ warnings?: string[] } | undefined>("/orders/cancel", { order_id: orderId });
      // Either 202 or 204: in both cases the row keeps polling until the
      // order's own status changes. We never render "cancelled" on our own
      // authority.
      const warnings = answer?.warnings ?? [];
      if (warnings.length > 0) {
        toast.error("Parent canceled. Some child orders could not be canceled.", { description: warnings.join("\n") });
      } else {
        toast(algoParent ? "Cancel sent. The child orders are canceled too." : "Cancel sent");
      }
    } catch (err) {
      setCancelling((s) => {
        const n = new Set(s);
        n.delete(orderId);
        return n;
      });
      notifyError(err);
    }
  }

  const allocations = useQuery<Allocation[]>({
    queryKey: ["/orders", selected?.order_id, "allocations"],
    queryFn: () => api.get<Allocation[]>(allocationsPath(selected!.order_id)),
    enabled: selected !== null && selected.is_block,
  });
  const portfolioCode = (id: string) => portfolios.find((p) => p.portfolio_id === id)?.code ?? id.slice(0, 8);

  // The hold reason comes from the approvals queue. It lists only portfolios where
  // the user may approve; other users see the plain badge.
  const anyHeld = (orders.data ?? []).some((o) => o.status === "pending_approval");
  const held = useQuery<PendingOrder[]>({
    queryKey: ["/approvals"],
    queryFn: () => api.get<PendingOrder[]>("/approvals"),
    enabled: anyHeld,
    refetchInterval: live ? false : 5000,
  });
  const holdReason = new Map((held.data ?? []).map((h) => [h.order_id, h.reason]));

  // No client-side filtering or sorting: the server returns the page already
  // ordered (trade time desc, nulls last, then booked desc).
  const rows = filterOrders(orders.data ?? [], statusFilter, query);
  const groups = groupChildren(rows);
  const windowFull = (orders.data ?? []).length >= BLOTTER_LIMIT;

  function renderRow(o: BlotterRow, child: boolean, kids: number) {
    const isCancelling = cancelling.has(o.order_id) && !TERMINAL.has(o.status);
    const canCancel = !TERMINAL.has(o.status) && !isCancelling;
    const algo = o.algo;
    const slice = o.contingency === "algo";
    const shown = open.has(o.order_id);
    return (
      <TableRow
        key={o.order_id}
        onClick={() => setSelected(o)}
        className={cn("cursor-pointer", o.order_id === followOrderId && "bg-primary/10")}
      >
        <TableCell className="num"><TipText cell={placedCell(o)} /></TableCell>
        <TableCell className="num"><TipText cell={tradeTimeCell(o)} /></TableCell>
        <TableCell className="num">{fmtLocal(o.booked_at)}</TableCell>
        <TableCell className="num">{fmtLocal(o.updated_at)}</TableCell>
        <TableCell className={child ? "pl-8" : undefined}>
          <div className="flex flex-col items-start">
            {kids > 0 && (
              <Button type="button" size="xs" variant="ghost" className="-ml-2" aria-label={shown ? "Hide child orders" : "Show child orders"} aria-expanded={shown}
                onClick={(e) => { e.stopPropagation(); toggle(o.order_id); }}>
                {shown ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
                <span className="num text-xs text-muted-foreground">{kids}</span>
              </Button>
            )}
            {o.instrument_name ? (
              <Tooltip>
                <TooltipTrigger asChild><span>{o.instrument_symbol ?? o.instrument_id}</span></TooltipTrigger>
                <TooltipContent>{o.instrument_name}</TooltipContent>
              </Tooltip>
            ) : (
              <span>{o.instrument_symbol ?? o.instrument_id}</span>
            )}
            {slice ? <Pill className="num" tone="info">slice</Pill> : o.parent_order_id && <Pill className="num" tone="info">roll leg</Pill>}
            {o.client_order_id.startsWith("combo-") && <Pill className="num">{o.client_order_id}</Pill>}
          </div>
        </TableCell>
        <TableCell><SideBadge side={o.side} /></TableCell>
        <TableCell>
          <div className="flex flex-col items-start">
            {o.order_type}{o.stop_price != null && <span className="num text-muted-foreground"> @ {o.stop_price}</span>}
            {o.is_block && <Badge variant="secondary">Block</Badge>}
            {algo && <Pill className="num" tone="info">{algo.kind.toUpperCase()}</Pill>}
            {o.contingency && !slice && <Pill className="num" tone="info">{o.contingency}</Pill>}
            {o.synthetic && <Pill className="num" tone="warn">synthetic</Pill>}
          </div>
        </TableCell>
        <TableCell>{isCancelling ? <Pill>cancelling…</Pill> : <AlgoStatus row={o} />}
          {o.status === "pending_approval" && (
            <Tooltip>
              <TooltipTrigger asChild><span><Pill className="mt-0.5" tone="warn">awaiting approval</Pill></span></TooltipTrigger>
              <TooltipContent>{holdReason.get(o.order_id) ?? "Held for approval. The order timeline shows why."}</TooltipContent>
            </Tooltip>
          )}
          {o.cancel_reason && <div className="max-w-48 truncate text-xs text-muted-foreground" title={o.cancel_reason}>{o.cancel_reason}</div>}
        </TableCell>
        <TableCell className={numeric}>{o.original_qty}</TableCell>
        <TableCell className={numeric}>{o.cum_qty}</TableCell>
        <TableCell className={numeric}>{o.leaves_qty}</TableCell>
        <TableCell className={numeric}>
          {o.avg_px ?? "—"}
          {algo && <div className="text-xs text-muted-foreground">arrival {algo.arrival_px}</div>}
        </TableCell>
        <TableCell className="min-w-32">
          {algo && (
            <div className="flex flex-col gap-1">
              <Progress value={Math.min(100, algo.progress * 100)} aria-label="Algo progress" />
              <span className="num text-xs">{progressLabel(algo, o.original_qty)}</span>
            </div>
          )}
        </TableCell>
        <TableCell className={numeric}>{algo ? slippageLabel(algo.slippage_bps) : ""}</TableCell>
        <TableCell className={numeric}>{formatFees(o.fees)}</TableCell>
        <TableCell className="text-right">
          {(mayCancelAny || o.principal_id === me?.principal_id) && <Button
            size="xs"
            variant="destructive"
            disabled={!canCancel}
            title={algo ? "Cancels the child orders too" : slice ? "Cancels this slice only; the algo keeps going" : undefined}
            onClick={(e) => {
              e.stopPropagation();
              cancel(o.order_id, !!algo);
            }}
          >
            {isCancelling ? "Cancelling…" : "Cancel"}
          </Button>}
        </TableCell>
      </TableRow>
    );
  }

  const HEAD: [string, boolean][] = [
    ["Placed", false], ["Trade time", false], ["Booked", false], ["Updated", false], ["Instrument", false], ["Side", false], ["Type", false], ["Status", false],
    ["Qty", true], ["Cum", true], ["Leaves", true], ["Avg px", true], ["Progress", false], ["Slippage", true], ["Fees", true], ["", false],
  ];
  const followTone = followedStatus === null || followedStatus === "submitted" ? "muted" : ORDER_STATUS_TONE[followedStatus] ?? "muted";

  return (
    <div className="flex flex-col gap-3">
      {!controlled && (
        <div className="flex flex-wrap items-center gap-3">
          <h2 className="text-sm font-semibold">Blotter</h2>
          {viewable.length > 1 && (
            <PortfolioPicker portfolios={viewable} value={portfolioId} onChange={setPortfolioId} allLabel="All portfolios" />
          )}
        </div>
      )}

      {followOrderId !== null && (
        <Notice
          tone={followTone === "sell" ? "error" : followTone === "buy" ? "success" : "info"}
          title={
            followedStatus === null
              ? "Watching your order…"
              : followedStatus === "submitted"
                ? "Your order is recorded, not yet routed"
                : `Your order is ${followedStatus}`
          }
        >
          <span className="num">{followOrderId}</span>
          {followedStatus === "submitted" &&
            " — it has not reached a broker yet. If it stays here, it was never routed: cancel it below."}
          {followed.isError && " — could not read this order back; check the rows below."}
        </Notice>
      )}

      <Sheet open={selected !== null} onOpenChange={(open) => { if (!open) setSelected(null); }}>
        <SheetContent className="w-full overflow-y-auto sm:max-w-xl">
          {selected && (
            <>
              <SheetHeader>
                <SheetTitle>
                  {selected.instrument_symbol ?? selected.instrument_id} · {selected.side} <span className="num">{selected.original_qty}</span>
                </SheetTitle>
                <SheetDescription className="num text-xs">{selected.order_id} · {selected.portfolio_code}</SheetDescription>
              </SheetHeader>
              <div className="px-4 pb-4">
                {selected.algo && <AlgoDetail row={selected} />}
                {selected.cum_qty > 0 && <ExecutionQuality orderId={selected.order_id} />}
                {selected.is_block && (
                  <div className="mb-4 flex flex-col gap-2">
                    <div className="flex items-center justify-between">
                      <span className="text-sm font-semibold">Block order</span>
                      <Button asChild size="xs" variant="outline"><Link to={reportHref(selected.order_id)}>Allocation report</Link></Button>
                    </div>
                    <div className="rounded-md border">
                      <Table>
                        <TableHeader>
                          <TableRow><TableHead>From</TableHead><TableHead>To</TableHead><TableHead className="text-right">Qty</TableHead><TableHead className="text-right">Price</TableHead></TableRow>
                        </TableHeader>
                        <TableBody>
                          {(allocations.data ?? []).map((a) => (
                            <TableRow key={a.id}>
                              <TableCell>{portfolioCode(a.from_portfolio_id)}</TableCell>
                              <TableCell>{portfolioCode(a.to_portfolio_id)}</TableCell>
                              <TableCell className={numeric}>{fmtNum(a.qty)}</TableCell>
                              <TableCell className={numeric}>{fmtNum(a.price)}</TableCell>
                            </TableRow>
                          ))}
                          {(allocations.data ?? []).length === 0 && (
                            <TableRow><TableCell colSpan={4} className="text-center text-muted-foreground">Nothing is allocated yet.</TableCell></TableRow>
                          )}
                        </TableBody>
                      </Table>
                    </div>
                  </div>
                )}
                <OrderTimeline orderId={selected.order_id} eventsPath="/orders" apiGet={api.get} />
              </div>
            </>
          )}
        </SheetContent>
      </Sheet>

      {orders.isLoading ? (
        <Spinner />
      ) : (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                {HEAD.map(([h, n], i) => <TableHead key={i} className={n ? "text-right" : undefined}>{h}</TableHead>)}
              </TableRow>
            </TableHeader>
            <TableBody>
              {groups.flatMap((g) => [
                renderRow(g.row, false, g.children.length),
                ...(open.has(g.row.order_id) ? g.children.map((c) => renderRow(c, true, 0)) : []),
              ])}
              {windowFull && (
                <TableRow>
                  <TableCell colSpan={16} className="text-center text-xs text-muted-foreground">
                    Showing the {BLOTTER_LIMIT} most recent orders; older ones are not listed.
                  </TableCell>
                </TableRow>
              )}
              {rows.length === 0 && (
                <TableRow>
                  <TableCell colSpan={16} className="py-4 text-center text-muted-foreground">No orders.</TableCell>
                </TableRow>
              )}
            </TableBody>
          </Table>
        </div>
      )}
    </div>
  );
}
