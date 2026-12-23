import { useEffect, useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { useNavigate, useSearchParams } from "react-router-dom";
import { ListView, type ListColumn, type RowAction } from "../../components/ListView";
import { Notice } from "../../components/common";
import { PortfolioPicker } from "../../components/PortfolioPicker";
import { api } from "../../api/client";
import { useLive } from "../../api/liveUpdates";
import { formatFees } from "../../fees";
import type { Me } from "../../access";
import type { CurrencyTotals } from "../../api/types";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { positionLabel } from "../../tradeTimes";
import { Badge } from "@/components/ui/badge";
import { usePortfolioTotals, useRollTargets } from "../../api/hooks";
import { positionsRefetchMs } from "../../api/liveUpdatesCore";
import { daysUntil, rollOffer, venueToday } from "../../futures";
import { RollDialog, type RollTarget } from "../../components/trading/RollDialog";
import type { PositionRow } from "../../positions";
import { DAY_PNL_NOTE, priceDetails, priceLabel } from "../../venueSources";
import { exposureShares, fmtAmount, fmtPrice, fmtQty, pickBook } from "../../portfolioView";
import { cn } from "@/lib/utils";
import { useNow } from "@/hooks/use-now";

export type { PositionRow };

// The book last picked here, so the page reopens on it.
const BOOK_KEY = "oms-positions-book";
const remembered = () => { try { return localStorage.getItem(BOOK_KEY); } catch { return null; } };
const remember = (id: string) => { try { localStorage.setItem(BOOK_KEY, id); } catch { /* private mode */ } };

const toneClass = (v: number | null | undefined) => (v === null || v === undefined ? undefined : v < 0 ? "text-sell" : v > 0 ? "text-buy" : undefined);

/** A dotted-underline label or figure whose explanation is in a tooltip. */
function Hint({ children, tip }: { children: ReactNode; tip: ReactNode }) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button type="button" className="cursor-help rounded-sm underline decoration-dotted underline-offset-2 outline-none focus-visible:ring-2 focus-visible:ring-ring/50">
          {children}
        </button>
      </TooltipTrigger>
      <TooltipContent>{tip}</TooltipContent>
    </Tooltip>
  );
}

/** A small "!" beside a figure that leaves positions out; why is in the tooltip. */
function LeftOut({ tip }: { tip: string }) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button type="button" aria-label={tip}
          className="inline-flex size-4 cursor-help items-center justify-center rounded-full bg-warn/15 text-[10px] font-bold text-warn outline-none focus-visible:ring-2 focus-visible:ring-ring/50">
          !
        </button>
      </TooltipTrigger>
      <TooltipContent>{tip}</TooltipContent>
    </Tooltip>
  );
}

function Figure({ label, value, tone, note }: { label: ReactNode; value: string; tone?: string; note?: string | null }) {
  return (
    <span className="inline-flex items-baseline gap-1.5">
      <span className="text-xs text-muted-foreground">{label}</span>
      <span className={cn("num font-semibold", tone)}>{value}</span>
      {note && <LeftOut tip={note} />}
    </span>
  );
}

const plural = (n: number, one: string) => `${n} ${one}${n === 1 ? "" : "s"}`;

/** One line of totals for one currency (no FX: currencies are never summed). */
function SummaryLine({ t }: { t: CurrencyTotals }) {
  const unpriced = t.unpriced > 0 ? `${t.unpriced} of ${plural(t.positions, "position")} without a price, left out of these totals` : null;
  const dayMissing = t.day_pnl_missing > 0 ? `${t.day_pnl_missing} of ${plural(t.open, "open position")} left out: no price or no previous close` : null;
  const dayKnown = t.day_pnl_missing < t.open;
  return (
    <div className="flex flex-wrap items-baseline gap-x-7 gap-y-1.5 rounded-md border bg-card px-4 py-2.5 text-sm">
      <span className="min-w-10 font-semibold">{t.currency}</span>
      <Figure label="Market value" value={fmtAmount(t.market_value)} note={unpriced} />
      <Figure label="Unrealized" value={fmtAmount(t.unrealized_pnl)} tone={toneClass(t.unrealized_pnl)} note={unpriced} />
      <Figure label={<Hint tip={DAY_PNL_NOTE}>Day P&L</Hint>} value={dayKnown ? fmtAmount(t.day_pnl) : "—"}
        tone={dayKnown ? toneClass(t.day_pnl) : undefined} note={dayMissing} />
      <Figure label="Realized" value={fmtAmount(t.realized_pnl)} tone={toneClass(t.realized_pnl)} />
      <Figure label="Gross exposure" value={fmtAmount(t.gross_exposure)} note={unpriced} />
      <Figure label="Positions" value={String(t.open)} />
    </div>
  );
}

/**
 * The Positions page: the positions of one book (portfolio), with a book picker,
 * one summary line per currency and the list of positions. Not a
 * portfolio-analysis tool: what a trader glances at before deciding how to execute.
 * The book is in the URL (?book=CODE), so a link opens the same book.
 */
export function PositionsPage({ me }: { me: Me }) {
  const viewable = me.portfolios.filter((p) => p.can_view);
  const [params, setParams] = useSearchParams();
  const portfolioId = pickBook(viewable, params.get("book"), remembered());
  const book = viewable.find((p) => p.portfolio_id === portfolioId) ?? null;

  useEffect(() => {
    if (book && params.get("book") !== book.code) setParams((p) => { p.set("book", book.code); return p; }, { replace: true });
  }, [book, params, setParams]);

  const pick = (id: string | null) => {
    const b = viewable.find((p) => p.portfolio_id === id);
    if (!b) return;
    remember(b.portfolio_id);
    setParams((p) => { p.set("book", b.code); return p; });
  };
  return <BookPositions me={me} portfolioId={portfolioId} onPick={pick} />;
}

/** The same, as a panel (Trade entry's Positions tab): the book is local state, not in the URL. */
export function PositionsPanel({ me }: { me: Me }) {
  const viewable = me.portfolios.filter((p) => p.can_view);
  const [picked, setPicked] = useState<string | null>(null);
  const portfolioId = pickBook(viewable, picked, remembered());
  const pick = (id: string | null) => { if (id) { remember(id); setPicked(id); } };
  return <BookPositions me={me} portfolioId={portfolioId} onPick={pick} />;
}

function BookPositions({ me, portfolioId, onPick }: { me: Me; portfolioId: string | null; onPick: (id: string | null) => void }) {
  const viewable = me.portfolios.filter((p) => p.can_view);
  const book = viewable.find((p) => p.portfolio_id === portfolioId) ?? null;
  const navigate = useNavigate();
  const live = useLive();
  const positions = useQuery<PositionRow[]>({
    queryKey: ["/portfolios", portfolioId, "positions"],
    queryFn: () => api.get<PositionRow[]>(`/portfolios/${portfolioId}/positions`),
    enabled: portfolioId !== null,
    // live notices cover moves and fills; the timer covers the clock (feeds going quiet, the bell)
    refetchInterval: positionsRefetchMs(live),
  });
  const rows = positions.data ?? [];
  const shares = exposureShares(rows);

  // Futures: a held contract near its roll date gets a badge and a Roll action.
  const targets = useRollTargets(portfolioId, live);
  const [rollTarget, setRollTarget] = useState<RollTarget | null>(null);
  const today = venueToday();
  const offerFor = (p: PositionRow) => rollOffer(p, targets.data ?? [], today);

  // Totals are per currency and priced by the server, contract size included.
  const totals = usePortfolioTotals(portfolioId, live).data;
  const now = useNow(1000); // price ages ("12 s") tick

  if (portfolioId === null || !book) return <Notice tone="info">You have no portfolio to view.</Notice>;

  const money = (v: number | null) => <span className={toneClass(v)}>{fmtAmount(v)}</span>;
  const columns: ListColumn<PositionRow>[] = [
    {
      id: "instrument", label: "Instrument", value: (p) => positionLabel(p).text, filter: "text",
      cell: (p) => {
        const l = positionLabel(p);
        const o = offerFor(p);
        const d = o?.due ? daysUntil(today, o.rollDate) : 0;
        return (
          <>
            {l.tooltip ? (
              <Tooltip>
                <TooltipTrigger asChild><span>{l.text}</span></TooltipTrigger>
                <TooltipContent>{l.tooltip}</TooltipContent>
              </Tooltip>
            ) : (
              <span>{l.text}</span>
            )}
            {o?.due && (
              <Badge variant="outline" className="ml-2 border-warn/50 text-warn">
                {d > 0 ? `Roll in ${d}d` : d === 0 ? "Roll today" : "Roll overdue"}
              </Badge>
            )}
          </>
        );
      },
    },
    { id: "net_qty", label: "Net qty", value: (p) => p.net_qty, align: "right", filter: "range", cell: (p) => fmtQty(p.net_qty) },
    { id: "avg_cost", label: "Avg cost", value: (p) => p.avg_cost, align: "right", filter: "range", cell: (p) => fmtPrice(p.avg_cost) },
    {
      id: "price", label: "Price", value: (p) => p.mark, align: "right", filter: "range",
      // The price source ("IBKR · close 12-17", "no price" and why) is in the tooltip.
      cell: (p) => {
        const l = priceLabel(p, now);
        return (
          <Tooltip>
            <TooltipTrigger asChild>
              <button
                type="button"
                aria-label={p.mark === null ? `No price: ${l.sub}` : `Price ${fmtPrice(p.mark)}, ${l.sub}`}
                className={cn(
                  "cursor-help rounded-sm underline decoration-dotted underline-offset-2 outline-none focus-visible:ring-2 focus-visible:ring-ring/50",
                  p.mark === null ? "text-sell" : l.tone === "warn" && "text-warn",
                )}
              >
                {p.mark === null ? "no price" : fmtPrice(p.mark)}
              </button>
            </TooltipTrigger>
            <TooltipContent>
              <div>{l.sub}</div>
              {priceDetails(p).map((line) => <div key={line}>{line}</div>)}
            </TooltipContent>
          </Tooltip>
        );
      },
    },
    { id: "market_value", label: "Market value", value: (p) => p.market_value, align: "right", filter: "range", cell: (p) => fmtAmount(p.market_value) },
    { id: "unrealized_pnl", label: "Unrealized", value: (p) => p.unrealized_pnl, align: "right", filter: "range", cell: (p) => money(p.unrealized_pnl) },
    { id: "day_pnl", label: "Day P&L", value: (p) => p.day_pnl, align: "right", filter: "range", cell: (p) => money(p.day_pnl) },
    { id: "realized_pnl", label: "Realized", value: (p) => p.realized_pnl, align: "right", filter: "range", cell: (p) => money(p.realized_pnl) },
    {
      id: "share", label: "% of exposure", value: (p) => shares.get(p.instrument_id) ?? null, align: "right",
      cell: (p) => {
        const s = shares.get(p.instrument_id) ?? null;
        return (
          <span className="inline-flex items-center justify-end gap-2">
            <span className="h-1 w-14 rounded-full bg-muted" aria-hidden="true">
              <span className="block h-1 rounded-full bg-primary" style={{ width: `${s ?? 0}%` }} />
            </span>
            <span className="min-w-10 text-muted-foreground">{s === null ? "—" : `${s}%`}</span>
          </span>
        );
      },
    },
    { id: "other_fees", label: "Fees", value: (p) => formatFees(p.other_fees), align: "right", noSort: true, defaultHidden: true },
  ];
  const actions: RowAction<PositionRow>[] = [
    {
      label: "Trade",
      onSelect: (p) => navigate(`/?instrument=${encodeURIComponent(p.instrument_id)}&q=${encodeURIComponent(p.instrument_symbol ?? "")}`),
    },
    {
      label: "Orders",
      onSelect: (p) => navigate(`/orders?book=${encodeURIComponent(book.code)}&q=${encodeURIComponent(p.instrument_symbol ?? p.instrument_id)}`),
    },
    {
      label: "Roll", hidden: (p) => !offerFor(p),
      onSelect: (p) => {
        const o = offerFor(p);
        if (!o) return;
        setRollTarget({
          portfolioId: p.portfolio_id, portfolioCode: book.code, root: o.root, netQty: p.net_qty,
          nearInstrumentId: o.nearInstrumentId, nearSymbol: o.nearSymbol,
          farInstrumentId: o.farInstrumentId, farSymbol: o.farSymbol,
        });
      },
    },
  ];

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-3">
        <PortfolioPicker portfolios={viewable} value={portfolioId} onChange={onPick} className="w-72" />
      </div>

      {rows.length > 0 && totals && totals.currencies.length > 0 && (
        <section aria-label="Summary" className="flex flex-col gap-1.5">
          {totals.currencies.map((t) => <SummaryLine key={t.currency} t={t} />)}
        </section>
      )}

      <ListView
        id="positions"
        rows={positions.data}
        columns={columns}
        rowKey={(p) => p.instrument_id}
        noun={{ one: "position", many: "positions" }}
        search={(p) => `${p.instrument_symbol ?? ""} ${p.instrument_name ?? ""}`}
        searchPlaceholder="Search instrument…"
        actions={actions}
        loading={positions.isLoading}
        error={positions.error}
        empty={`No positions in ${book.code}.`}
      />
      <RollDialog target={rollTarget} onClose={() => setRollTarget(null)} />
    </div>
  );
}
