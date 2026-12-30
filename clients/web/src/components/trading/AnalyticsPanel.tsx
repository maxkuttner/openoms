import { useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import {
  CONTEXT_TABS, TAB_LABELS, fundingSummary, keyFigures, periodsPerYear, ratePct, shownTab,
  type AnalyticsContext, type FundingPoint,
} from "../../analytics";
import type { HeaderQuote } from "../../marketStream";
import { fetchBars } from "../market/useMarketStream";
import { Notice } from "../common";

/** GET /instruments/{id}/figures. */
export type InstrumentFigures = {
  instrument_class: string;
  asset_class: string;
  dividend_yield: number | null;
  funding: FundingPoint[];
};

const storeKey = (c: AnalyticsContext) => `trade-analytics:${c}`;

/** The panel's tab for a context, remembered per context in this browser. */
export function useAnalyticsTab(context: AnalyticsContext): [string, (t: string) => void] {
  const [, bump] = useState(0);
  const remembered = typeof localStorage === "undefined" ? null : localStorage.getItem(storeKey(context));
  const tab = shownTab(context, remembered);
  const set = (t: string) => {
    localStorage.setItem(storeKey(context), t);
    bump((n) => n + 1);
  };
  return [tab, set];
}

const num = (n: number) => n.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: n < 10 ? 4 : 2 });
const pct = (v: number) => `${(v * 100).toFixed(1)}%`;
const day = (ms: number) => new Date(ms).toISOString().slice(0, 10);

function Stat({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex flex-col gap-0.5">
      <span className="text-xs text-muted-foreground">{label}</span>
      <span className="num text-sm">{children}</span>
    </div>
  );
}

/**
 * The bottom of Trade entry: analytics for what the screen is on. Options and an open
 * strategy ticket render their own content into `onSlot` (a portal target), so their
 * state stays where it lives; other listings show key figures, perpetuals funding too.
 */
export function AnalyticsPanel({
  context, title, tab, onTab, onSlot, instrumentId, quote, figures,
}: {
  context: AnalyticsContext;
  title: string;
  tab: string;
  onTab: (t: string) => void;
  onSlot: (el: HTMLDivElement | null) => void;
  instrumentId: number;
  quote: HeaderQuote;
  figures: InstrumentFigures | undefined;
}) {
  const tabs = CONTEXT_TABS[context];
  const portal = context === "options" || context === "strategy";
  return (
    <section className="flex h-full min-w-0 flex-col gap-2" aria-label="Analytics">
      <div className="flex flex-wrap items-center gap-3">
        <h2 className="text-sm font-medium">{title}</h2>
        {tabs.length > 1 && (
          <Tabs value={tab} onValueChange={onTab}>
            <TabsList>{tabs.map((t) => <TabsTrigger key={t} value={t}>{TAB_LABELS[t]}</TabsTrigger>)}</TabsList>
          </Tabs>
        )}
      </div>
      <div className="min-h-0 flex-1">
        {portal && <div ref={onSlot} className="h-full" />}
        {!portal && tab === "figures" && <KeyFiguresView instrumentId={instrumentId} quote={quote} figures={figures} />}
        {!portal && tab === "funding" && <FundingView points={figures?.funding ?? []} />}
      </div>
    </section>
  );
}

/** Last price and change, the latest session's range and volume, 30-day volatility, the year's range, dividend yield. */
function KeyFiguresView({ instrumentId, quote, figures }: { instrumentId: number; quote: HeaderQuote; figures: InstrumentFigures | undefined }) {
  const bars = useQuery({
    queryKey: ["/market/bars", instrumentId, "1D", "figures"],
    queryFn: () => fetchBars(instrumentId, "1D", undefined, 260),
    staleTime: 60_000,
    refetchOnWindowFocus: false,
  });
  const f = keyFigures(bars.data?.bars ?? [], periodsPerYear(figures?.asset_class ?? null));
  return (
    <div className="flex flex-wrap gap-x-8 gap-y-3">
      <Stat label="Last">{quote.last === null ? "—" : num(quote.last)}</Stat>
      <Stat label="Change vs prev close">
        {quote.changePct === null ? "—" : (
          <span className={quote.changePct >= 0 ? "text-buy" : "text-sell"}>{quote.changePct >= 0 ? "+" : ""}{quote.changePct.toFixed(2)}%</span>
        )}
      </Stat>
      <Stat label={f.day ? `Day range · ${day(f.day.time)}` : "Day range"}>{f.day ? `${num(f.day.low)} – ${num(f.day.high)}` : "—"}</Stat>
      <Stat label="Volume">{f.day ? f.day.volume.toLocaleString() : "—"}</Stat>
      <Stat label="Realised vol (30 days)">{f.vol30 === null ? "—" : pct(f.vol30)}</Stat>
      <Stat label={f.range ? `Range (${f.range.days} days)` : "Range"}>{f.range ? `${num(f.range.low)} – ${num(f.range.high)}` : "—"}</Stat>
      {figures?.asset_class === "EQUITY" && (
        <Stat label="Dividend yield">{figures.dividend_yield === null ? "—" : pct(figures.dividend_yield)}</Stat>
      )}
      {bars.data?.note && bars.data.bars.length === 0 && <Notice tone="info">{bars.data.note}</Notice>}
    </div>
  );
}

/** The funding rates the venue applied to this contract, newest first. */
function FundingView({ points }: { points: FundingPoint[] }) {
  const s = fundingSummary(points);
  if (!s) return <Notice tone="info">No funding payments recorded for this contract.</Notice>;
  return (
    <div className="flex h-full min-h-0 flex-col gap-2">
      <div className="flex flex-wrap gap-x-8 gap-y-3">
        <Stat label="Latest rate">{ratePct(s.latest.rate)}</Stat>
        <Stat label="Paid">{new Date(s.latest.paid_at).toLocaleString()}</Stat>
        <Stat label={`Mean of last ${points.length}`}>{ratePct(s.mean)}</Stat>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        <Table className="text-xs">
          <TableHeader><TableRow><TableHead className="h-6">Paid</TableHead><TableHead className="h-6 text-right">Rate</TableHead></TableRow></TableHeader>
          <TableBody>
            {points.map((p) => (
              <TableRow key={p.paid_at}>
                <TableCell className="num py-0.5">{new Date(p.paid_at).toLocaleString()}</TableCell>
                <TableCell className={`num py-0.5 text-right ${p.rate >= 0 ? "" : "text-sell"}`}>{ratePct(p.rate)}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </div>
  );
}
