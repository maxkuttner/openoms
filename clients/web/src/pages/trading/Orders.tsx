import { useState } from "react";
import { useSearchParams } from "react-router-dom";
import { Input } from "@/components/ui/input";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import type { Me } from "../../access";
import { PortfolioPicker } from "../../components/PortfolioPicker";
import { TradeBlotter } from "../../components/trading/TradeBlotter";
import type { StatusFilter } from "../../orders";

const FILTERS: [StatusFilter, string][] = [["all", "All"], ["open", "Open"], ["filled", "Filled"], ["closed", "Closed"]];

/** Every order the user may see: status buckets and search over the blotter (portfolio picker, cancel, timeline). */
export function OrdersPage({ me }: { me: Me }) {
  const viewable = me.portfolios.filter((p) => p.can_view);
  // A link can open it on one book, a status bucket and a search
  // (Positions › Orders: ?book=CODE&q=SYMBOL; Trade's working orders: ?status=open&q=SYMBOL).
  const [params] = useSearchParams();
  const linked = viewable.find((p) => p.code === params.get("book"))?.portfolio_id ?? null;
  const linkedStatus = FILTERS.find(([v]) => v === params.get("status"))?.[0] ?? "all";
  const [filter, setFilter] = useState<StatusFilter>(linkedStatus);
  const [query, setQuery] = useState(params.get("q") ?? "");
  const [portfolioId, setPortfolioId] = useState<string | null>(linked);
  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <PortfolioPicker portfolios={viewable} value={portfolioId} onChange={setPortfolioId} allLabel="All portfolios" />
        <Tabs value={filter} onValueChange={(v) => setFilter(v as StatusFilter)}>
          <TabsList>{FILTERS.map(([v, l]) => <TabsTrigger key={v} value={v}>{l}</TabsTrigger>)}</TabsList>
        </Tabs>
        <Input
          aria-label="Search orders"
          placeholder="Order id, client id or symbol…"
          value={query}
          onChange={(e) => setQuery(e.currentTarget.value)}
          className="h-8 w-64"
        />
      </div>
      <TradeBlotter portfolios={me.portfolios} statusFilter={filter} query={query}
        portfolioId={portfolioId} onPortfolioChange={setPortfolioId} />
    </div>
  );
}
