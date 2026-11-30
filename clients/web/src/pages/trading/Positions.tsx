import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Select, Stat } from "../../components/form";
import { Spinner } from "../../components/common";
import { api } from "../../api/client";
import { useLive } from "../../api/liveUpdates";
import { numeric } from "../../components/trading/table";
import { formatFees } from "../../fees";
import type { Me } from "../../access";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { positionLabel } from "../../tradeTimes";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { usePortfolioTotals, useRollTargets } from "../../api/hooks";
import { positionsRefetchMs } from "../../api/liveUpdatesCore";
import { daysUntil, rollOffer, venueToday } from "../../futures";
import { RollDialog, type RollTarget } from "../../components/trading/RollDialog";
import type { PositionRow } from "../../positions";
import { DAY_PNL_NOTE, dayPnlTotal, priceLabel, unpricedText } from "../../venueSources";
import { cn } from "@/lib/utils";
import { useNow } from "@/hooks/use-now";

export type { PositionRow };

// mark, market_value, unrealized_pnl and day_pnl are null when the price
// ladder finds no price (or, for Day P&L, no previous close). Render them as
// "—" (the price cell as "no price" and why), NEVER as 0: a zero silently
// misstates P&L, and P&L is exactly the number someone glances at before
// deciding something.
const num = (v: number | null | undefined) => (v === null || v === undefined ? "—" : v);

/** Positions of one portfolio. Pass `portfolioId` to control it from outside (the picker then hides). */
export function PositionsPage({ me, portfolioId: controlled }: { me: Me; portfolioId?: string | null }) {
  const viewable = me.portfolios.filter((p) => p.can_view);
  const [own, setPortfolioId] = useState<string | null>(viewable[0]?.portfolio_id ?? null);
  const portfolioId = controlled === undefined ? own : controlled;

  const live = useLive();
  const positions = useQuery<PositionRow[]>({
    queryKey: ["/portfolios", portfolioId, "positions"],
    queryFn: () => api.get<PositionRow[]>(`/portfolios/${portfolioId}/positions`),
    enabled: portfolioId !== null,
    // live notices cover moves and fills; the timer covers the clock (feeds going quiet, the bell)
    refetchInterval: positionsRefetchMs(live),
  });

  const rows = positions.data ?? [];

  // Futures: a held contract near its roll date gets a badge and a Roll action.
  // The OMS names each held contract's roll target, overdue ones included.
  const targets = useRollTargets(portfolioId, live);
  const [rollTarget, setRollTarget] = useState<RollTarget | null>(null);
  const today = venueToday();
  const offerFor = (p: PositionRow) => rollOffer(p, targets.data ?? [], today);
  const portfolioCode = me.portfolios.find((x) => x.portfolio_id === portfolioId)?.code ?? "";

  // Totals are per currency (no FX) and priced by the server, contract size
  // included; unpriced positions are left out of the mark-dependent sums.
  const totals = usePortfolioTotals(portfolioId, live).data;
  const unpriced = totals ? unpricedText(totals) : null;
  const dayMissing = totals?.currencies.reduce((n, c) => n + c.day_pnl_missing, 0) ?? 0;
  const open = totals?.currencies.reduce((n, c) => n + c.open, 0) ?? 0;
  const now = useNow(1000); // price ages ("12 s") tick

  const tone = (v: number) => (v < 0 ? "neg" : v > 0 ? "pos" : undefined);
  const COLS: [string, boolean][] = [
    ["Instrument", false], ["Net qty", true], ["Avg cost", true], ["Price", true], ["Market value", true],
    ["Unrealized P&L", true], ["Day P&L", true], ["Realized P&L", true], ["Other fees", true], ["", false],
  ];
  const dayPnlLabel = (text: string) => (
    <Tooltip>
      <TooltipTrigger asChild>
        <button type="button" className="cursor-help rounded-sm underline decoration-dotted underline-offset-2 outline-none focus-visible:ring-2 focus-visible:ring-ring/50">
          {text}
        </button>
      </TooltipTrigger>
      <TooltipContent>{DAY_PNL_NOTE}</TooltipContent>
    </Tooltip>
  );

  return (
    <div className="flex flex-col gap-3">
      <div className="flex items-end justify-between gap-3">
        <h2 className="text-sm font-semibold">Positions</h2>
        {controlled === undefined && viewable.length > 1 && (
          <Select
            className="w-52"
            label="Portfolio"
            data={viewable.map((p) => ({ value: p.portfolio_id, label: p.code }))}
            value={portfolioId}
            onChange={(v) => v && setPortfolioId(v)}
          />
        )}
      </div>

      {rows.length > 0 && totals && (
        <div className="flex flex-col gap-1">
          {totals.currencies.map((t) => (
            <div key={t.currency} className="grid grid-cols-1 gap-2 sm:grid-cols-5">
              <Stat label={`Unrealized P&L · ${t.currency}`} value={t.unrealized_pnl.toFixed(2)} tone={tone(t.unrealized_pnl)} />
              <Stat label={`Realized P&L · ${t.currency}`} value={t.realized_pnl.toFixed(2)} tone={tone(t.realized_pnl)} />
              <Stat label={`Market value · ${t.currency}`} value={t.market_value.toFixed(2)} />
              <Stat
                label={dayPnlLabel(`Day P&L · ${t.currency}`)}
                value={dayPnlTotal(t)}
                tone={dayPnlTotal(t) === "—" ? undefined : tone(t.day_pnl)}
              />
              <Stat label={`Gross exposure · ${t.currency}`} value={t.gross_exposure.toFixed(2)} />
            </div>
          ))}
          {unpriced && <p className="text-xs text-muted-foreground">{unpriced}; they are left out of these totals.</p>}
          {dayMissing > 0 && (
            <p className="text-xs text-muted-foreground">
              {dayMissing} of {open} open position{open === 1 ? "" : "s"} without Day P&L (no price or no
              previous close) {dayMissing === 1 ? "is" : "are"} left out of it.
            </p>
          )}
          <p className="text-xs text-muted-foreground">{DAY_PNL_NOTE}.</p>
        </div>
      )}

      {portfolioId === null ? (
        <p className="text-muted-foreground">No portfolio to view.</p>
      ) : positions.isLoading ? (
        <Spinner />
      ) : (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                {COLS.map(([h, n]) => (
                  <TableHead key={h} className={n ? "text-right" : undefined}>{h === "Day P&L" ? dayPnlLabel(h) : h}</TableHead>
                ))}
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((p) => (
                <TableRow key={p.instrument_id}>
                  <TableCell>
                    {(() => {
                      const l = positionLabel(p);
                      return l.tooltip ? (
                        <Tooltip>
                          <TooltipTrigger asChild><span>{l.text}</span></TooltipTrigger>
                          <TooltipContent>{l.tooltip}</TooltipContent>
                        </Tooltip>
                      ) : (
                        <span>{l.text}</span>
                      );
                    })()}
                    {(() => {
                      const o = offerFor(p);
                      if (!o?.due) return null;
                      const d = daysUntil(today, o.rollDate);
                      return (
                        <Badge variant="outline" className="ml-2 border-warn/50 text-warn">
                          {d > 0 ? `Roll in ${d}d` : d === 0 ? "Roll today" : "Roll overdue"}
                        </Badge>
                      );
                    })()}
                  </TableCell>
                  <TableCell className={numeric}>{p.net_qty}</TableCell>
                  <TableCell className={numeric}>{p.avg_cost}</TableCell>
                  <TableCell className={numeric}>
                    {(() => {
                      const l = priceLabel(p, now);
                      return (
                        <Tooltip>
                          <TooltipTrigger asChild>
                            <button
                              type="button"
                              aria-label={p.mark === null ? `No price: ${l.sub}` : `Price ${l.text}, ${l.sub}`}
                              className="inline-flex cursor-help flex-col items-end rounded-sm leading-tight outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                            >
                              <span className={cn(p.mark === null && "text-sell")}>{l.text}</span>
                              <span className={cn("text-[11px]", l.tone === "warn" ? "text-warn" : "text-muted-foreground")}>{l.sub}</span>
                            </button>
                          </TooltipTrigger>
                          <TooltipContent>
                            {p.mark === null ? `No price: ${l.sub}` : p.mark_ts ? `${l.sub} · as of ${new Date(p.mark_ts).toLocaleString()}` : l.sub}
                          </TooltipContent>
                        </Tooltip>
                      );
                    })()}
                  </TableCell>
                  <TableCell className={numeric}>{num(p.market_value)}</TableCell>
                  <TableCell className={numeric}>{num(p.unrealized_pnl)}</TableCell>
                  <TableCell className={numeric}>{num(p.day_pnl)}</TableCell>
                  <TableCell className={numeric}>{p.realized_pnl}</TableCell>
                  <TableCell className={numeric}>{formatFees(p.other_fees)}</TableCell>
                  <TableCell className="text-right">
                    {(() => {
                      const o = offerFor(p);
                      if (!o) return null;
                      return (
                        <Button size="xs" variant={o.due ? "default" : "secondary"} onClick={() => setRollTarget({
                          portfolioId: p.portfolio_id, portfolioCode, root: o.root, netQty: p.net_qty,
                          nearInstrumentId: o.nearInstrumentId, nearSymbol: o.nearSymbol,
                          farInstrumentId: o.farInstrumentId, farSymbol: o.farSymbol,
                        })}>Roll</Button>
                      );
                    })()}
                  </TableCell>
                </TableRow>
              ))}
              {rows.length === 0 && (
                <TableRow>
                  <TableCell colSpan={10} className="py-4 text-center text-muted-foreground">No positions.</TableCell>
                </TableRow>
              )}
            </TableBody>
          </Table>
        </div>
      )}
      <RollDialog target={rollTarget} onClose={() => setRollTarget(null)} />
    </div>
  );
}
