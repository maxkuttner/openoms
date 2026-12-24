import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useSearchParams } from "react-router-dom";
import { ListView, type ListColumn, type RowAction } from "../../components/ListView";
import { Notice } from "../../components/common";
import { PortfolioPicker } from "../../components/PortfolioPicker";
import { api } from "../../api/client";
import { useLive } from "../../api/liveUpdates";
import { formatFees } from "../../fees";
import type { Me } from "../../access";
import { isAdmin } from "../../access";
import { moneyValue, moneyView, type Money } from "../../money";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { positionLabel } from "../../tradeTimes";
import { Badge } from "@/components/ui/badge";
import { usePortfolioTotals, useRollTargets } from "../../api/hooks";
import { positionsRefetchMs } from "../../api/liveUpdatesCore";
import { daysUntil, rollOffer, venueToday } from "../../futures";
import { RollDialog, type RollTarget } from "../../components/trading/RollDialog";
import type { PositionRow } from "../../positions";
import { priceDetails, priceLabel } from "../../venueSources";
import { exposureShares, fmtAmount, fmtPrice, fmtQty, leftOutOfTotal, pickBook } from "../../portfolioView";
import { cn } from "@/lib/utils";
import { useNow } from "@/hooks/use-now";

export type { PositionRow };

// The book last picked here, so the page reopens on it.
const BOOK_KEY = "oms-positions-book";
const remembered = () => { try { return localStorage.getItem(BOOK_KEY); } catch { return null; } };
const remember = (id: string) => { try { localStorage.setItem(BOOK_KEY, id); } catch { /* private mode */ } };

const toneClass = (v: number | null | undefined) => (v === null || v === undefined ? undefined : v < 0 ? "text-sell" : v > 0 ? "text-buy" : undefined);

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

/** A money field: the base amount (original and rate in the tooltip), or a dash and a "!" without a rate. */
function MoneyCell({ m, base, tone }: { m: Money | null; base: string | null; tone?: boolean }) {
  const v = moneyView(m, base);
  const text = <span className={tone ? toneClass(v.value) : undefined}>{v.text}</span>;
  if (v.warn) return <span className="inline-flex items-center gap-1.5">{text}<LeftOut tip={v.warn} /></span>;
  if (!v.tip) return text;
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button type="button" className="cursor-help rounded-sm underline decoration-dotted underline-offset-2 outline-none focus-visible:ring-2 focus-visible:ring-ring/50">
          {text}
        </button>
      </TooltipTrigger>
      <TooltipContent>{v.tip}</TooltipContent>
    </Tooltip>
  );
}

/** A figure of the Total row. */
const total = (v: number | null, tone = true) => <span className={tone ? toneClass(v) : undefined}>{v === null ? "—" : fmtAmount(v)}</span>;

/**
 * The Positions page: the positions of one book (portfolio), with a book picker,
 * the list of positions and a Total row in the book's base currency. Not a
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

  // Futures: a held contract near its roll date gets a badge and a Roll action.
  const targets = useRollTargets(portfolioId, live);
  const [rollTarget, setRollTarget] = useState<RollTarget | null>(null);
  const today = venueToday();
  const offerFor = (p: PositionRow) => rollOffer(p, targets.data ?? [], today);

  // Totals are in the base currency and summed by the server, from the rows' converted amounts.
  const totals = usePortfolioTotals(portfolioId, live).data;
  const now = useNow(1000); // price ages ("12 s") tick

  if (portfolioId === null || !book) return <Notice tone="info">You have no portfolio to view.</Notice>;

  // The totals' answer is fresher than /auth/me's, after an admin sets the base currency.
  const base = totals ? totals.base_currency : book.base_currency;
  const shares = exposureShares(rows, base);
  const hb = base ? ` (${base})` : "";
  const moneyCol = (id: "market_value" | "unrealized_pnl" | "day_pnl" | "realized_pnl", label: string, tone: boolean): ListColumn<PositionRow> => ({
    id, label: label + hb, value: (p) => moneyValue(p[id], base), align: "right", filter: "range",
    cell: (p) => <MoneyCell m={p[id]} base={base} tone={tone} />,
  });
  const open = totals?.currencies.reduce((n, c) => n + c.open, 0) ?? 0;
  const leftOut = base ? leftOutOfTotal(rows, base) : [];
  const footer = base && totals?.base ? {
    instrument: (
      <span className="inline-flex items-center gap-1.5">
        Total
        {leftOut.length > 0 && <LeftOut tip={`Left out: ${leftOut.join(", ")}`} />}
      </span>
    ),
    market_value: total(totals.base.market_value, false),
    unrealized_pnl: total(totals.base.unrealized_pnl),
    day_pnl: total(totals.base.day_pnl_missing >= open ? null : totals.base.day_pnl),
    realized_pnl: total(totals.base.realized_pnl),
  } : totals ? {
    instrument: isAdmin(me)
      ? <Link to="/admin/portfolios" className="font-normal text-primary underline-offset-2 hover:underline">Set a base currency</Link>
      : <span className="font-normal text-muted-foreground">No base currency</span>,
  } : undefined;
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
    { id: "avg_cost", label: "Avg cost", value: (p) => p.avg_cost, align: "right", filter: "range", cell: (p) => `${fmtPrice(p.avg_cost)} ${p.currency}` },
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
                {p.mark === null ? "no price" : `${fmtPrice(p.mark)} ${p.currency}`}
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
    moneyCol("market_value", "Market value", false),
    moneyCol("unrealized_pnl", "Unrealized", true),
    moneyCol("day_pnl", "Day P&L", true),
    moneyCol("realized_pnl", "Realized", true),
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
        footer={footer}
      />
      <RollDialog target={rollTarget} onClose={() => setRollTarget(null)} />
    </div>
  );
}
