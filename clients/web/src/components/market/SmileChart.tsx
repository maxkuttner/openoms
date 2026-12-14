import { Area, CartesianGrid, ComposedChart, Line, ReferenceLine, XAxis, YAxis } from "recharts";
import { ChartContainer, ChartTooltip, ChartTooltipContent, type ChartConfig } from "@/components/ui/chart";
import type { Skew, SmilePoint } from "../../strategyModel";

const config = {
  iv: { label: "IV (mid)", color: "var(--primary)" },
  band: { label: "Bid–ask IV", color: "var(--muted-foreground)" },
} satisfies ChartConfig;

const pct = (v: number) => `${(v * 100).toFixed(1)}%`;
const pts = (v: number) => `${v >= 0 ? "+" : ""}${(v * 100).toFixed(1)} pts`;

/** The expiry's implied volatility by strike, with the bid–ask band, the spot and the 25-delta skew. */
export function SmileChart({ points, spot, skew }: {
  points: SmilePoint[];
  spot: number | null;
  skew: Skew | null;
}) {
  if (points.length < 2) {
    return <p className="p-3 text-xs text-muted-foreground">No smile yet: it needs two-sided prices on at least two strikes and the underlying's price.</p>;
  }
  const data = points.map((p) => ({
    strike: p.strike,
    iv: p.iv,
    band: [p.bidIv ?? p.iv, p.askIv ?? p.iv] as [number, number],
  }));
  return (
    <div className="flex min-h-0 flex-1 flex-col gap-2">
      <div className="num flex flex-wrap gap-4 text-xs">
        <span>25Δ risk reversal {skew ? pts(skew.riskReversal) : "—"}</span>
        <span>25Δ butterfly {skew ? pts(skew.butterfly) : "—"}</span>
      </div>
      <ChartContainer config={config} className="min-h-[220px] w-full flex-1">
        <ComposedChart data={data} margin={{ left: 4, right: 12, top: 18 }}>
          <CartesianGrid vertical={false} />
          <XAxis dataKey="strike" type="number" domain={["dataMin", "dataMax"]} tickLine={false} fontSize={11} />
          <YAxis tickFormatter={(v: number) => `${Math.round(v * 100)}%`} width={40} tickLine={false} fontSize={11} domain={["auto", "auto"]} />
          <ChartTooltip
            content={<ChartTooltipContent labelFormatter={(_, p) => `Strike ${p?.[0]?.payload?.strike ?? ""}`}
              formatter={(v, name) => (
                <span className="num">{config[name as keyof typeof config]?.label}: {Array.isArray(v) ? `${pct(Number(v[0]))} – ${pct(Number(v[1]))}` : pct(Number(v))}</span>
              )} />}
          />
          <Area dataKey="band" type="monotone" stroke="none" fill="var(--color-band)" fillOpacity={0.2} isAnimationActive={false} />
          <Line dataKey="iv" type="monotone" stroke="var(--color-iv)" strokeWidth={2} dot={{ r: 2 }} isAnimationActive={false} />
          {spot !== null && <ReferenceLine x={spot} stroke="var(--muted-foreground)" strokeDasharray="4 4" label={{ value: "ATM", position: "top", fontSize: 10 }} />}
        </ComposedChart>
      </ChartContainer>
    </div>
  );
}
