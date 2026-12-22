import { useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Download } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { cn } from "@/lib/utils";
import { api, ApiError } from "../../api/client";
import { Notice, Spinner } from "../../components/common";
import { downloadCsv } from "../../components/download";
import { Select } from "../../components/form";
import { SideBadge } from "../../components/status";
import { ListView, type ListColumn } from "../../components/ListView";
import { useSession } from "../../shell/session";
import { fmtLocal } from "../../tradeTimes";
import type { Statement, StatementFee, StatementLine, StatementSummary, StatementTrade } from "../../api/types";
import {
  SECTIONS, closeText, csvPath, feesText, fmtMoney, fmtOpt, canLoad, isFinished, lastFinishedDay, lineNote, pnlClass, rangeCsvPath, rangeProblem, statementPath,
  type RangeKind, type Section,
} from "../../statements";

const errText = (e: unknown) => (e instanceof ApiError ? `${e.status}: ${e.message}` : String(e));
/** A money cell: the amount, or a dash and the reason. Never 0 for a missing value. */
function Money({ n, currency, note }: { n?: number | null; currency: string; note: string }) {
  if (n == null) return <span className="text-muted-foreground" title={note}>—</span>;
  return <span className={pnlClass(n)}>{fmtMoney(n, currency)}</span>;
}

const moneyCol = <T,>(id: string, label: string, value: (r: T) => number | null | undefined, currency: (r: T) => string, note: (r: T) => string = () => ""): ListColumn<T> => ({
  id, label, value, filter: "range", align: "right",
  cell: (r) => <Money n={value(r)} currency={currency(r)} note={note(r)} />,
});

function SummaryTab({ s }: { s: Statement }) {
  const columns: ListColumn<StatementSummary>[] = [
    { id: "currency", label: "Currency", value: (c) => c.currency, filter: "list" },
    moneyCol<StatementSummary>("realized", "Realized P&L", (c) => c.realized_pnl_day, (c) => c.currency),
    {
      id: "total", label: "Total P&L", value: (c) => c.total_pnl, filter: "range", align: "right",
      cell: (c) => (
        <>
          <Money n={c.total_pnl} currency={c.currency} note="" />
          {c.total_pnl == null && <span className="ml-2 text-xs text-muted-foreground">no total while a line has no close</span>}
        </>
      ),
    },
    { id: "unpriced", label: "Lines without a close", value: (c) => c.unpriced_lines, filter: "range", align: "right" },
    { id: "fees", label: "Fees", value: (c) => feesText(c.fees), filter: "text", cell: (c) => <span className="num">{feesText(c.fees)}</span> },
  ];
  return (
    <ListView
      id="statement-summary"
      rows={s.summary}
      columns={columns}
      rowKey={(c) => c.currency}
      noun={{ one: "currency", many: "currencies" }}
      initialSort={{ id: "currency" }}
      empty="No activity or positions on this day."
    />
  );
}

function PositionsTab({ s }: { s: Statement }) {
  const columns: ListColumn<StatementLine>[] = [
    {
      id: "instrument", label: "Instrument", value: (l) => l.symbol, filter: "text",
      cell: (l) => {
        const note = lineNote(l);
        return <>{l.symbol}{note && <span className="ml-2 text-xs text-muted-foreground">{note}</span>}</>;
      },
    },
    { id: "currency", label: "Currency", value: (l) => l.currency, filter: "list", defaultHidden: true },
    { id: "open_qty", label: "Open qty", value: (l) => l.open_qty, filter: "range", align: "right", cell: (l) => fmtOpt(l.open_qty) },
    { id: "open_cost", label: "Open cost", value: (l) => l.open_avg_cost, filter: "range", align: "right", cell: (l) => fmtOpt(l.open_avg_cost) },
    { id: "close_qty", label: "Close qty", value: (l) => l.close_qty, filter: "range", align: "right", cell: (l) => fmtOpt(l.close_qty) },
    { id: "close_cost", label: "Close cost", value: (l) => l.close_avg_cost, filter: "range", align: "right", cell: (l) => fmtOpt(l.close_avg_cost) },
    {
      id: "close_px", label: "Close px", value: (l) => l.close_px, filter: "range", align: "right",
      cell: (l) => (
        <>
          {fmtOpt(l.close_px)}
          {l.close_px != null && <span className="ml-2 text-xs text-muted-foreground">{closeText(l.close_kind, l.close_date)}</span>}
        </>
      ),
    },
    moneyCol<StatementLine>("realized", "Realized", (l) => l.realized_pnl_day, (l) => l.currency),
    moneyCol<StatementLine>("unrealized", "Unrealized", (l) => l.unrealized_close, (l) => l.currency, lineNote),
    moneyCol<StatementLine>("total", "Total", (l) => l.total_pnl, (l) => l.currency, lineNote),
  ];
  return (
    <ListView
      id="statement-positions"
      rows={s.positions}
      columns={columns}
      rowKey={(l) => l.instrument_id}
      noun={{ one: "position", many: "positions" }}
      search={(l) => l.symbol}
      searchPlaceholder="Search instrument…"
      initialSort={{ id: "instrument" }}
      empty="No positions on this day."
    />
  );
}

type Indexed<T> = T & { i: number };
const indexed = <T,>(rows: T[]): Indexed<T>[] => rows.map((r, i) => ({ ...r, i }));

function TradesTab({ s }: { s: Statement }) {
  const rows = useMemo(() => indexed(s.trades), [s.trades]);
  const columns: ListColumn<Indexed<StatementTrade>>[] = [
    { id: "time", label: "Time", value: (t) => t.at, cell: (t) => fmtLocal(t.at) },
    { id: "instrument", label: "Instrument", value: (t) => t.symbol, filter: "text" },
    { id: "side", label: "Side", value: (t) => t.side, filter: "list", cell: (t) => <SideBadge side={t.side} /> },
    { id: "qty", label: "Qty", value: (t) => t.qty, filter: "range", align: "right", cell: (t) => fmtOpt(t.qty) },
    { id: "price", label: "Price", value: (t) => t.price, filter: "range", align: "right", cell: (t) => `${fmtOpt(t.price)} ${t.currency}` },
    { id: "source", label: "Source", value: (t) => t.source, filter: "list" },
    { id: "venue", label: "Venue", value: (t) => t.venue ?? "—", filter: "list" },
  ];
  return (
    <ListView
      id="statement-trades"
      rows={rows}
      columns={columns}
      rowKey={(t) => String(t.i)}
      noun={{ one: "trade", many: "trades" }}
      search={(t) => `${t.symbol} ${t.source} ${t.venue ?? ""}`}
      searchPlaceholder="Search instrument, source or venue…"
      initialSort={{ id: "time" }}
      empty="No trades on this day."
    />
  );
}

function FeesTab({ s }: { s: Statement }) {
  const rows = useMemo(() => indexed(s.fees), [s.fees]);
  const columns: ListColumn<Indexed<StatementFee>>[] = [
    { id: "time", label: "Time", value: (f) => f.at, cell: (f) => fmtLocal(f.at) },
    { id: "instrument", label: "Instrument", value: (f) => f.symbol, filter: "text" },
    { id: "amount", label: "Amount", value: (f) => f.amount, filter: "range", align: "right", cell: (f) => fmtMoney(f.amount, f.currency) },
    {
      id: "effect", label: "Effect", value: (f) => f.effect, filter: "list",
      cell: (f) => <span className={cn(!f.moves_pnl && "text-muted-foreground")}>{f.moves_pnl ? f.effect : `${f.effect} (not in P&L)`}</span>,
    },
    { id: "source", label: "Source", value: (f) => f.source, filter: "list" },
  ];
  return (
    <ListView
      id="statement-fees"
      rows={rows}
      columns={columns}
      rowKey={(f) => String(f.i)}
      noun={{ one: "fee", many: "fees" }}
      search={(f) => `${f.symbol} ${f.effect} ${f.source}`}
      searchPlaceholder="Search instrument, effect or source…"
      initialSort={{ id: "time" }}
      empty="No fees on this day."
    />
  );
}

/** Daily statement of a portfolio for a finished UTC day, with CSV downloads. */
export function StatementsPage() {
  const { me } = useSession();
  const portfolios = me.portfolios.filter((p) => p.can_view);
  const now = Date.now();
  const last = lastFinishedDay(now);
  const [portfolioId, setPortfolioId] = useState<string | null>(portfolios[0]?.portfolio_id ?? null);
  const [date, setDate] = useState(last);
  const [loaded, setLoaded] = useState<{ portfolioId: string; date: string } | null>(null);
  const [tab, setTab] = useState<Section>("summary");
  const [from, setFrom] = useState(last);
  const [to, setTo] = useState(last);

  const path = loaded ? statementPath(loaded.portfolioId, loaded.date) : "";
  const q = useQuery<Statement>({ queryKey: [path], queryFn: () => api.get<Statement>(path), enabled: loaded !== null });
  const loadable = canLoad(portfolioId, date, now);
  const range = rangeProblem(from, to, now);
  const codeOf = (id: string) => portfolios.find((p) => p.portfolio_id === id)?.code ?? id;
  const exportRange = (kind: RangeKind) => void downloadCsv(rangeCsvPath(portfolioId!, kind, from, to), `${kind}-${codeOf(portfolioId!)}-${from}-${to}.csv`);

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-end gap-3">
        <h2 className="mr-2 text-base font-semibold">Statements</h2>
        <div className="w-48"><Select data={portfolios.map((p) => ({ value: p.portfolio_id, label: p.code }))} value={portfolioId} onChange={(v) => { setPortfolioId(v); setLoaded(null); }} placeholder="Portfolio" /></div>
        <label className="flex flex-col gap-1 text-xs text-muted-foreground">UTC day
          <Input type="date" className="h-8 w-40" value={date} max={last} onChange={(e) => { setDate(e.currentTarget.value); setLoaded(null); }} />
        </label>
        <Button size="xs" disabled={!loadable} onClick={() => setLoaded({ portfolioId: portfolioId!, date })}>Load</Button>
      </div>
      {portfolios.length === 0 && <Notice tone="info">You have no portfolio with view access.</Notice>}
      {!isFinished(date, now) && <Notice tone="warning">{date === "" ? "Pick a day." : `Pick a finished UTC day: ${last} or earlier.`}</Notice>}
      {q.isError && <Notice title="Could not load the statement.">{errText(q.error)}</Notice>}
      {q.isLoading && <Spinner />}
      {loaded && q.data && (
        <Tabs value={tab} onValueChange={(v) => setTab(v as Section)}>
          <div className="flex items-center justify-between">
            <TabsList>{SECTIONS.map((s) => <TabsTrigger key={s.value} value={s.value}>{s.label}</TabsTrigger>)}</TabsList>
            <Button size="xs" variant="outline" onClick={() => void downloadCsv(csvPath(loaded.portfolioId, loaded.date, tab), `statement-${q.data.portfolio_code}-${loaded.date}-${tab}.csv`)}>
              <Download className="size-3.5" /> Download CSV
            </Button>
          </div>
          <p className="text-xs text-muted-foreground">{q.data.portfolio_code} · {q.data.date} UTC day · generated {fmtLocal(q.data.generated_at)}</p>
          <TabsContent value="summary"><SummaryTab s={q.data} /></TabsContent>
          <TabsContent value="positions"><PositionsTab s={q.data} /></TabsContent>
          <TabsContent value="trades"><TradesTab s={q.data} /></TabsContent>
          <TabsContent value="fees"><FeesTab s={q.data} /></TabsContent>
        </Tabs>
      )}
      <section className="flex flex-col gap-2 rounded-md border bg-card p-3">
        <h3 className="text-sm font-semibold">Export a range of UTC days</h3>
        <div className="flex flex-wrap items-end gap-3">
          <label className="flex flex-col gap-1 text-xs text-muted-foreground">From
            <Input type="date" className="h-8 w-40" value={from} max={last} onChange={(e) => setFrom(e.currentTarget.value)} />
          </label>
          <label className="flex flex-col gap-1 text-xs text-muted-foreground">To (included)
            <Input type="date" className="h-8 w-40" value={to} max={last} onChange={(e) => setTo(e.currentTarget.value)} />
          </label>
          <Button size="xs" variant="outline" disabled={portfolioId === null || range !== null} onClick={() => exportRange("trades")}>
            <Download className="size-3.5" /> Trades CSV
          </Button>
          <Button size="xs" variant="outline" disabled={portfolioId === null || range !== null} onClick={() => exportRange("fees")}>
            <Download className="size-3.5" /> Fees CSV
          </Button>
        </div>
        {range && <p className="text-xs text-muted-foreground">{range}</p>}
      </section>
    </div>
  );
}
