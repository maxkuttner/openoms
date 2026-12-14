import { useMemo, useState } from "react";
import { CartesianGrid, Line, LineChart, ReferenceLine, XAxis, YAxis } from "recharts";
import { ChartContainer, ChartTooltip, ChartTooltipContent, type ChartConfig } from "@/components/ui/chart";
import { Slider } from "@/components/ui/slider";
import {
  CONTRACT_SIZE, chanceOfProfit, expiryStats, filledIvs, legIvs, netGreeks, payoffCurve, priceRange,
  type Market, type ModelLeg,
} from "../../strategyModel";
import { yearsTo } from "../../optionModel";
import type { StrategyLeg } from "./types";

const DAY = 86_400_000;

const config = {
  expiry: { label: "At expiry", color: "var(--muted-foreground)" },
  at: { label: "On the date", color: "var(--primary)" },
} satisfies ChartConfig;

const dollars = (v: number) => {
  const r = Math.round(v);
  return `${r < 0 ? "−" : ""}$${Math.abs(r).toLocaleString()}`;
};
/** Fixed decimals without a "−0.00". */
const fixed = (v: number, digits: number) => (Math.abs(v) < 0.5 * 10 ** -digits ? 0 : v).toFixed(digits);
const extreme = (v: number | "unlimited") => (v === "unlimited" ? "Unlimited" : dollars(v * CONTRACT_SIZE));

/**
 * The strategy's P&L in dollars by underlying price: at expiry and on a chosen date at
 * shifted IVs (Black-Scholes, each leg at the IV its premium implies), plus its stats and net greeks.
 */
export function StrategyPayoff({ legs, market }: { legs: StrategyLeg[]; market: Market | null }) {
  const [days, setDays] = useState(0);
  const [shift, setShift] = useState(0);
  const now = useMemo(() => new Date(), []);

  const modelLegs: ModelLeg[] = useMemo(() => legs.map((l) => ({
    kind: l.optionKind === "CALL" ? "call" : "put",
    strike: l.strike,
    side: l.side,
    quantity: l.quantity ?? 1,
    premium: l.referencePrice!,
  })), [legs]);
  const stats = expiryStats(modelLegs);
  const daysLeft = market ? Math.max(0, Math.floor(yearsTo(market.expiresAt, now) * 365)) : 0;
  const day = Math.min(days, daysLeft);
  const at = new Date(now.getTime() + day * DAY);
  const ivs = useMemo(() => (market ? filledIvs(legIvs(modelLegs, market, now)) : null), [modelLegs, market, now]);
  const avgIv = ivs ? ivs.reduce((a, b) => a + b, 0) / ivs.length : null;
  const spot = market?.spot ?? modelLegs.reduce((a, l) => a + l.strike, 0) / modelLegs.length;

  const data = useMemo(() => {
    const range = priceRange(modelLegs, spot);
    if (market && ivs) {
      const when = new Date(now.getTime() + day * DAY);
      return payoffCurve(modelLegs, ivs, market, when, shift / 100, range).map((p) => ({
        s: p.s, expiry: p.expiry * CONTRACT_SIZE, at: p.at * CONTRACT_SIZE,
      }));
    }
    return payoffCurve(modelLegs, modelLegs.map(() => 0.3), { spot, rate: 0, div: 0, expiresAt: now }, now, 0, range)
      .map((p) => ({ s: p.s, expiry: p.expiry * CONTRACT_SIZE }));
  }, [modelLegs, market, ivs, spot, now, day, shift]);

  const chance = market && avgIv !== null ? chanceOfProfit(modelLegs, market, avgIv, now) : null;
  const g = market && ivs ? netGreeks(modelLegs, ivs.map((v) => Math.max(0.005, v + shift / 100)), market, at) : null;
  const dateLabel = day === 0 ? "Today" : at.toLocaleDateString(undefined, { month: "short", day: "numeric" });

  return (
    <div className="flex flex-col gap-2">
      <ChartContainer config={config} className="h-[180px] w-full">
        <LineChart data={data} margin={{ left: 4, right: 8, top: 18 }}>
          <CartesianGrid vertical={false} />
          <XAxis dataKey="s" type="number" domain={["dataMin", "dataMax"]} tickFormatter={(v: number) => v.toFixed(0)} tickLine={false} fontSize={11} />
          <YAxis tickFormatter={(v: number) => dollars(v)} width={56} tickLine={false} fontSize={11} />
          <ChartTooltip content={<ChartTooltipContent labelFormatter={(_, p) => `Underlying ${Number(p?.[0]?.payload?.s ?? 0).toFixed(2)}`}
            formatter={(v, name) => <span className="num">{config[name as keyof typeof config]?.label}: {dollars(Number(v))}</span>} />} />
          <ReferenceLine y={0} stroke="var(--border)" />
          {market && <ReferenceLine x={market.spot} stroke="var(--muted-foreground)" strokeDasharray="4 4" label={{ value: "Now", position: "top", fontSize: 10 }} />}
          {stats.breakevens.map((b) => <ReferenceLine key={b} x={b} stroke="var(--warn)" strokeDasharray="2 3" />)}
          <Line dataKey="expiry" type="linear" stroke="var(--color-expiry)" strokeWidth={1.5} dot={false} isAnimationActive={false} />
          {market && <Line dataKey="at" type="monotone" stroke="var(--color-at)" strokeWidth={2} dot={false} isAnimationActive={false} />}
        </LineChart>
      </ChartContainer>

      {market && (
        <div className="grid grid-cols-2 gap-3 text-xs">
          <label className="flex flex-col gap-1.5">
            <span className="flex justify-between"><span>Date</span><span className="num">{dateLabel} · {daysLeft - day}d left</span></span>
            <Slider min={0} max={daysLeft} step={1} value={[day]} onValueChange={([v]) => setDays(v)} disabled={daysLeft === 0} aria-label="Date" />
          </label>
          <label className="flex flex-col gap-1.5">
            <span className="flex justify-between"><span>IV shift</span><span className="num">{shift >= 0 ? "+" : ""}{shift} pts</span></span>
            <Slider min={-30} max={30} step={1} value={[shift]} onValueChange={([v]) => setShift(v)} aria-label="IV shift" />
          </label>
        </div>
      )}

      <div className="grid grid-cols-2 gap-2 text-center">
        <Stat label="Max loss" value={extreme(stats.maxLoss)} tone="text-sell" />
        <Stat label="Max profit" value={extreme(stats.maxProfit)} tone="text-buy" />
        <Stat label={`Breakeven${stats.breakevens.length === 1 ? "" : "s"}`}
          value={stats.breakevens.length > 0 ? stats.breakevens.map((b) => b.toFixed(2)).join(" · ") : "—"} />
        <Stat label="Chance of profit" value={chance !== null ? `${(chance * 100).toFixed(0)}%` : "—"} />
      </div>
      {g && (
        <div className="grid grid-cols-2 gap-2 border-t pt-2 text-center" aria-label="Net greeks">
          <Stat label="Δ shares" value={fixed(g.delta, 1)} />
          <Stat label="Γ per $1" value={fixed(g.gamma, 2)} />
          <Stat label="Θ per day" value={dollars(g.theta)} />
          <Stat label="Vega per pt" value={dollars(g.vega)} />
        </div>
      )}
    </div>
  );
}

function Stat({ label, value, tone }: { label: string; value: string; tone?: string }) {
  return (
    <div>
      <div className="text-xs text-muted-foreground">{label}</div>
      <div className={`num font-semibold ${tone ?? ""}`}>{value}</div>
    </div>
  );
}
