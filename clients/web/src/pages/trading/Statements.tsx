import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Download } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { api, ApiError } from "../../api/client";
import { Notice, Spinner } from "../../components/common";
import { downloadCsv } from "../../components/download";
import { Select } from "../../components/form";
import { SideBadge } from "../../components/status";
import { numeric } from "../../components/trading/table";
import { useSession } from "../../shell/session";
import { fmtLocal } from "../../tradeTimes";
import type { Statement, StatementLine } from "../../api/types";
import {
  SECTIONS, closeText, csvPath, feesText, fmtMoney, fmtOpt, canLoad, isFinished, lastFinishedDay, lineNote, pnlClass, rangeCsvPath, rangeProblem, statementPath,
  type RangeKind, type Section,
} from "../../statements";

const errText = (e: unknown) => (e instanceof ApiError ? `${e.status}: ${e.message}` : String(e));
const Empty = ({ cols, text }: { cols: number; text: string }) => (
  <TableRow><TableCell colSpan={cols} className="py-4 text-center text-muted-foreground">{text}</TableCell></TableRow>
);

/** A money cell: the amount, or a dash and the reason. Never 0 for a missing value. */
function Money({ n, currency, note }: { n?: number | null; currency: string; note: string }) {
  if (n == null) return <span className="text-muted-foreground" title={note}>—</span>;
  return <span className={pnlClass(n)}>{fmtMoney(n, currency)}</span>;
}

function SummaryTab({ s }: { s: Statement }) {
  return (
    <div className="rounded-md border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Currency</TableHead><TableHead className="text-right">Realized P&L</TableHead>
            <TableHead className="text-right">Total P&L</TableHead><TableHead className="text-right">Lines without a close</TableHead>
            <TableHead>Fees</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {s.summary.map((c) => (
            <TableRow key={c.currency}>
              <TableCell>{c.currency}</TableCell>
              <TableCell className={numeric}><Money n={c.realized_pnl_day} currency={c.currency} note="" /></TableCell>
              <TableCell className={numeric}>
                <Money n={c.total_pnl} currency={c.currency} note="" />
                {c.total_pnl == null && <div className="text-xs text-muted-foreground">no total while a line has no close</div>}
              </TableCell>
              <TableCell className={numeric}>{c.unpriced_lines}</TableCell>
              <TableCell className="num">{feesText(c.fees)}</TableCell>
            </TableRow>
          ))}
          {s.summary.length === 0 && <Empty cols={5} text="No activity or positions on this day." />}
        </TableBody>
      </Table>
    </div>
  );
}

function PositionRow({ l }: { l: StatementLine }) {
  const note = lineNote(l);
  return (
    <TableRow>
      <TableCell>
        {l.symbol}
        {note && <div className="max-w-64 text-xs whitespace-normal text-muted-foreground">{note}</div>}
      </TableCell>
      <TableCell className={numeric}>{fmtOpt(l.open_qty)}</TableCell>
      <TableCell className={numeric}>{fmtOpt(l.open_avg_cost)}</TableCell>
      <TableCell className={numeric}>{fmtOpt(l.close_qty)}</TableCell>
      <TableCell className={numeric}>{fmtOpt(l.close_avg_cost)}</TableCell>
      <TableCell className={numeric}>
        {fmtOpt(l.close_px)}
        {l.close_px != null && <div className="text-xs text-muted-foreground">{closeText(l.close_kind, l.close_date)}</div>}
      </TableCell>
      <TableCell className={numeric}><Money n={l.realized_pnl_day} currency={l.currency} note="" /></TableCell>
      <TableCell className={numeric}><Money n={l.unrealized_close} currency={l.currency} note={note} /></TableCell>
      <TableCell className={numeric}><Money n={l.total_pnl} currency={l.currency} note={note} /></TableCell>
    </TableRow>
  );
}

function PositionsTab({ s }: { s: Statement }) {
  return (
    <div className="rounded-md border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Instrument</TableHead>
            <TableHead className="text-right">Open qty</TableHead><TableHead className="text-right">Open cost</TableHead>
            <TableHead className="text-right">Close qty</TableHead><TableHead className="text-right">Close cost</TableHead>
            <TableHead className="text-right">Close px</TableHead>
            <TableHead className="text-right">Realized</TableHead><TableHead className="text-right">Unrealized</TableHead>
            <TableHead className="text-right">Total</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {s.positions.map((l) => <PositionRow key={l.instrument_id} l={l} />)}
          {s.positions.length === 0 && <Empty cols={9} text="No positions on this day." />}
        </TableBody>
      </Table>
    </div>
  );
}

function TradesTab({ s }: { s: Statement }) {
  return (
    <div className="rounded-md border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Time</TableHead><TableHead>Instrument</TableHead><TableHead>Side</TableHead>
            <TableHead className="text-right">Qty</TableHead><TableHead className="text-right">Price</TableHead>
            <TableHead>Source</TableHead><TableHead>Venue</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {s.trades.map((t, i) => (
            <TableRow key={i}>
              <TableCell>{fmtLocal(t.at)}</TableCell><TableCell>{t.symbol}</TableCell><TableCell><SideBadge side={t.side} /></TableCell>
              <TableCell className={numeric}>{fmtOpt(t.qty)}</TableCell><TableCell className={numeric}>{fmtOpt(t.price)} {t.currency}</TableCell>
              <TableCell>{t.source}</TableCell><TableCell>{t.venue ?? "—"}</TableCell>
            </TableRow>
          ))}
          {s.trades.length === 0 && <Empty cols={7} text="No trades on this day." />}
        </TableBody>
      </Table>
    </div>
  );
}

function FeesTab({ s }: { s: Statement }) {
  return (
    <div className="rounded-md border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Time</TableHead><TableHead>Instrument</TableHead><TableHead className="text-right">Amount</TableHead>
            <TableHead>Effect</TableHead><TableHead>Source</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {s.fees.map((f, i) => (
            <TableRow key={i}>
              <TableCell>{fmtLocal(f.at)}</TableCell><TableCell>{f.symbol}</TableCell>
              <TableCell className={numeric}>{fmtMoney(f.amount, f.currency)}</TableCell>
              <TableCell className={cn(!f.moves_pnl && "text-muted-foreground")}>{f.moves_pnl ? f.effect : `${f.effect} (not in P&L)`}</TableCell>
              <TableCell>{f.source}</TableCell>
            </TableRow>
          ))}
          {s.fees.length === 0 && <Empty cols={5} text="No fees on this day." />}
        </TableBody>
      </Table>
    </div>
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
        <h2 className="mr-2 text-sm font-semibold">Statements</h2>
        <div className="w-48"><Select data={portfolios.map((p) => ({ value: p.portfolio_id, label: p.code }))} value={portfolioId} onChange={(v) => { setPortfolioId(v); setLoaded(null); }} placeholder="Portfolio" /></div>
        <label className="flex flex-col gap-1 text-xs text-muted-foreground">UTC day
          <Input type="date" className="h-8 w-40" value={date} max={last} onChange={(e) => { setDate(e.currentTarget.value); setLoaded(null); }} />
        </label>
        <Button size="xs" disabled={!loadable} onClick={() => setLoaded({ portfolioId: portfolioId!, date })}>Load</Button>
      </div>
      <p className="text-xs text-muted-foreground">
        A statement covers one UTC day (00:00 to 24:00 UTC) and only a finished day. Amounts are in the instrument currency, never added across currencies.
        A value with no stored close shows a dash and the reason.
      </p>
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
