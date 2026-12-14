import { useMemo } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CartesianGrid, Line, LineChart, XAxis, YAxis } from "recharts";
import { ChartContainer, ChartTooltip, ChartTooltipContent, type ChartConfig } from "@/components/ui/chart";
import { Progress } from "@/components/ui/progress";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ConfirmButton } from "../ConfirmButton";
import { notify } from "../notify";
import { api } from "../../api/client";
import {
  byExpiry, ivRange, MONEYNESS, surfaceGrid, termStructure, type Surface, type SweepStatus,
} from "../../volSurface";

const config = { atmIv: { label: "ATM IV", color: "var(--primary)" } } satisfies ChartConfig;
const pct = (v: number) => `${(v * 100).toFixed(1)}%`;
/** An axis tick: one decimal, dropped when it is .0 (whole points would repeat on a flat curve). */
const tick = (v: number) => `${(v * 100).toFixed(1).replace(/\.0$/, "")}%`;
const time = (iso: string) => new Date(iso).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
const date = (iso: string) => new Date(`${iso}T12:00:00Z`).toLocaleDateString([], { month: "short", day: "numeric", year: "2-digit", timeZone: "UTC" });

function sweepLine(s: SweepStatus | null, points: number, observed: string | null): string {
  if (s?.state === "queued") return "Sweep queued behind another underlying's";
  if (s?.state === "running") return `Sweeping: ${s.expiries_done} of ${s.expiries || "…"} expiries, ${s.points} IVs`;
  if (s?.state === "failed") return `Last sweep failed: ${s.error ?? "unknown error"}`;
  const tail = s?.state === "done" && s.unpriced > 0 ? ` · ${s.unpriced} contracts had no price` : "";
  return observed ? `${points} IVs, swept at ${time(observed)}${tail}` : "Not swept yet";
}

/** Term structure or volatility surface of an underlying's options, from the stored IV sweep. */
export function VolSurface({ underlyingId, venue, view }: { underlyingId: number; venue: string; view: "term" | "surface" }) {
  const qc = useQueryClient();
  const key = ["/instruments", underlyingId, "options/surface", venue];
  const surface = useQuery<Surface>({
    queryKey: key,
    queryFn: () => api.get<Surface>(`/instruments/${underlyingId}/options/surface?${new URLSearchParams({ venue })}`),
    refetchInterval: (q) => (q.state.data?.sweep && ["queued", "running"].includes(q.state.data.sweep.state) ? 2000 : false),
  });
  const start = useMutation({
    mutationFn: () => api.post<SweepStatus>(`/instruments/${underlyingId}/options/surface/sweep?${new URLSearchParams({ venue })}`, {}),
    onSuccess: () => void qc.invalidateQueries({ queryKey: key }),
    onError: (e: Error) => notify({ color: "red", title: "Sweep not started", message: e.message }),
  });

  const points = surface.data?.points ?? [];
  const sweep = surface.data?.sweep ?? null;
  const active = sweep?.state === "queued" || sweep?.state === "running";
  const observed = points.length ? points.reduce((a, p) => (p.observed_at > a ? p.observed_at : a), points[0].observed_at) : null;
  const expiries = useMemo(() => byExpiry(points, new Date()), [points]);
  const term = useMemo(() => termStructure(expiries), [expiries]);
  const grid = useMemo(() => surfaceGrid(expiries), [expiries]);
  // Columns no expiry reaches (a chain listing no strikes that far out) are left out.
  const shown = MONEYNESS.flatMap((m, i) => (grid.some((r) => r.cells[i] !== null) ? [i] : []));
  const range = ivRange(grid);
  const delayed = points.some((p) => p.delayed);

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-2">
      <div className="flex flex-wrap items-center gap-3 text-xs">
        <span className={sweep?.state === "failed" ? "text-sell" : "text-muted-foreground"}>{sweepLine(sweep, points.length, observed)}</span>
        {delayed && <span className="text-warn">Some quotes delayed</span>}
        <ConfirmButton size="sm" variant="outline" className="ml-auto" disabled={active || start.isPending}
          title="Sweep every expiry?" confirmLabel="Sweep" confirmVariant="default" onConfirm={() => start.mutate()}
          description={
            "Prices the strikes nearest 80, 85, … 120 % of the underlying's price on each listed expiry, 24 contracts at a time, for about a minute. " +
            "It only uses market data lines nobody else needs, and gives them back first. The IVs are stored in this OMS's database."
          }>
          {active ? "Sweeping…" : "Sweep"}
        </ConfirmButton>
      </div>
      {active && sweep && sweep.expiries > 0 && <Progress value={(100 * sweep.expiries_done) / sweep.expiries} className="h-1" />}

      {view === "term" && term.length >= 1 && (
        <ChartContainer config={config} className="min-h-[220px] w-full flex-1">
          <LineChart data={term} margin={{ left: 4, right: 12, top: 18 }}>
            <CartesianGrid vertical={false} />
            <XAxis dataKey="days" type="number" domain={[0, "dataMax"]} tickLine={false} fontSize={11}
              tickFormatter={(d: number) => `${Math.round(d)}d`} />
            <YAxis tickFormatter={tick} width={44} tickLine={false} fontSize={11} domain={["auto", "auto"]} />
            <ChartTooltip content={<ChartTooltipContent
              labelFormatter={(_, p) => { const e = p?.[0]?.payload; return e ? `${date(e.expiry)} · ${Math.round(e.days)} days` : ""; }}
              formatter={(v) => <span className="num">ATM IV {pct(Number(v))}</span>} />} />
            <Line dataKey="atmIv" type="monotone" stroke="var(--color-atmIv)" strokeWidth={2} dot={{ r: 3 }} isAnimationActive={false} />
          </LineChart>
        </ChartContainer>
      )}

      {view === "surface" && grid.length > 0 && (
        <div className="min-h-0 flex-1 overflow-auto">
          <Table className="num text-xs" aria-label="Volatility surface">
            <TableHeader>
              <TableRow>
                <TableHead>Expiry</TableHead>
                {shown.map((i) => <TableHead key={i} className="text-right">{Math.round(MONEYNESS[i] * 100)}%</TableHead>)}
              </TableRow>
            </TableHeader>
            <TableBody>
              {grid.map((r) => (
                <TableRow key={r.expiry}>
                  <TableCell className="whitespace-nowrap">{date(r.expiry)} <span className="text-muted-foreground">{Math.round(r.days)}d</span></TableCell>
                  {shown.map((i) => r.cells[i]).map((c, i) => (
                    <TableCell key={i} className="text-right"
                      style={c !== null && range ? { background: `color-mix(in oklab, var(--primary) ${Math.round(8 + 42 * ((c - range[0]) / (range[1] - range[0] || 1)))}%, transparent)` } : undefined}>
                      {c === null ? "—" : pct(c)}
                    </TableCell>
                  ))}
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
    </div>
  );
}
