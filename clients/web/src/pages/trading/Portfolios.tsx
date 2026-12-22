import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Area, AreaChart, CartesianGrid, XAxis, YAxis } from "recharts";
import { ChartContainer, ChartTooltip, ChartTooltipContent, type ChartConfig } from "@/components/ui/chart";
import type { Me } from "../../access";
import { api } from "../../api/client";
import type { BlotterRow } from "../../api/types";
import { Notice, Section } from "../../components/common";
import { ListView, type ListColumn } from "../../components/ListView";
import { SampleBadge } from "../../components/market/SampleBadge";
import { OrderStatus, SideBadge } from "../../components/status";
import type { PositionRow } from "../../positions";
import { fmtLocal } from "../../tradeTimes";
import { exposureShares, pickDefaultPortfolio, samplePnl } from "../../portfolioView";
import { PortfolioPicker } from "../../components/PortfolioPicker";
import { PositionsPage } from "./Positions";
import { usePortfolioTotals } from "../../api/hooks";
import { positionsRefetchMs } from "../../api/liveUpdatesCore";
import { useLive } from "../../api/liveUpdates";
import { unpricedText } from "../../venueSources";

const RECENT = 10;
const pnlConfig = { pnl: { label: "P&L", color: "var(--primary)" } } satisfies ChartConfig;

function Exposure({ portfolioId }: { portfolioId: string }) {
  const live = useLive();
  // Same query key as the positions table below, so this is one request.
  const positions = useQuery<PositionRow[]>({
    queryKey: ["/portfolios", portfolioId, "positions"],
    queryFn: () => api.get<PositionRow[]>(`/portfolios/${portfolioId}/positions`),
    refetchInterval: positionsRefetchMs(live),
  });
  const shares = exposureShares(positions.data ?? [], 5);
  // Same query key as the positions totals, so this is one request too.
  const totals = usePortfolioTotals(portfolioId, live).data;
  const unpriced = totals ? unpricedText(totals) : null;
  return (
    <Section title="Exposure by instrument">
      {shares.length === 0 ? (
        <p className="text-sm text-muted-foreground">No priced positions.</p>
      ) : (
        <ul className="flex flex-col gap-2.5">
          {shares.map((s) => (
            <li key={s.label} className="flex flex-col gap-1 text-xs">
              <div className="flex justify-between"><span>{s.label}</span><span className="num text-muted-foreground">{s.pct}%</span></div>
              <div className="h-1.5 rounded bg-muted"><div className="h-1.5 rounded bg-primary" style={{ width: `${s.pct}%` }} /></div>
            </li>
          ))}
        </ul>
      )}
      {unpriced && <p className="mt-3 text-xs text-muted-foreground">{unpriced}; left out.</p>}
    </Section>
  );
}

function PnlChart({ portfolioId }: { portfolioId: string }) {
  const data = samplePnl(portfolioId, 30);
  return (
    <Section title={<span className="flex items-center gap-2">P&L — last 30 days <SampleBadge /></span>}>
      <ChartContainer config={pnlConfig} className="h-[200px] w-full">
        <AreaChart data={data} margin={{ left: 4, right: 8 }}>
          <CartesianGrid vertical={false} />
          <XAxis dataKey="date" tickLine={false} axisLine={false} minTickGap={32} tickFormatter={(d: string) => d.slice(5)} />
          <YAxis tickLine={false} axisLine={false} width={56} />
          <ChartTooltip content={<ChartTooltipContent />} />
          <Area dataKey="pnl" type="monotone" stroke="var(--color-pnl)" fill="var(--color-pnl)" fillOpacity={0.15} />
        </AreaChart>
      </ChartContainer>
    </Section>
  );
}

function RecentOrders({ portfolioId }: { portfolioId: string }) {
  const orders = useQuery<BlotterRow[]>({
    queryKey: ["/orders", { portfolioId, limit: RECENT }],
    queryFn: () => api.get<BlotterRow[]>(`/orders?limit=${RECENT}&portfolio_id=${encodeURIComponent(portfolioId)}`),
  });
  const columns: ListColumn<BlotterRow>[] = [
    { id: "placed", label: "Placed", value: (o) => o.created_at, cell: (o) => fmtLocal(o.created_at) },
    { id: "instrument", label: "Instrument", value: (o) => o.instrument_symbol ?? o.instrument_id, filter: "text" },
    { id: "side", label: "Side", value: (o) => o.side, filter: "list", cell: (o) => <SideBadge side={o.side} /> },
    { id: "qty", label: "Qty", value: (o) => o.original_qty, align: "right", filter: "range" },
    { id: "avg_px", label: "Avg px", value: (o) => o.avg_px, align: "right", filter: "range", cell: (o) => o.avg_px ?? "—" },
    { id: "status", label: "Status", value: (o) => o.status, filter: "list", cell: (o) => <OrderStatus status={o.status} /> },
  ];
  return (
    <Section title="Recent orders">
      <ListView
        id="portfolio-recent-orders"
        rows={orders.data}
        columns={columns}
        rowKey={(o) => o.order_id}
        noun={{ one: "order", many: "orders" }}
        initialSort={{ id: "placed", dir: "desc" }}
        loading={orders.isLoading}
        empty="No orders."
      />
    </Section>
  );
}

/** One portfolio at a glance: totals and positions, exposure, P&L history and its latest orders. */
export function PortfoliosPage({ me }: { me: Me }) {
  const viewable = me.portfolios.filter((p) => p.can_view);
  const [picked, setPicked] = useState<string | null>(null);
  const portfolioId = picked ?? pickDefaultPortfolio(viewable);
  if (portfolioId === null) return <Notice tone="info">You have no portfolio to view.</Notice>;
  return (
    <div className="flex flex-col gap-3">
      {viewable.length > 1 && (
        <div className="flex items-center gap-2">
          <PortfolioPicker portfolios={viewable} value={portfolioId} onChange={(id) => id && setPicked(id)} className="w-72" />
        </div>
      )}
      <div className="grid grid-cols-1 gap-3 lg:grid-cols-3">
        <div className="lg:col-span-2"><PnlChart portfolioId={portfolioId} /></div>
        <Exposure portfolioId={portfolioId} />
      </div>
      <PositionsPage me={me} portfolioId={portfolioId} />
      <RecentOrders portfolioId={portfolioId} />
    </div>
  );
}
