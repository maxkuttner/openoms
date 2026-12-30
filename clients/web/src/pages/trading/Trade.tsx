import { useEffect, useState, type ReactNode } from "react";
import { useDefaultLayout } from "react-resizable-panels";
import { ResizableHandle, ResizablePanel, ResizablePanelGroup } from "@/components/ui/resizable";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useSearchParams } from "react-router-dom";
import { api } from "../../api/client";
import type { Instrument } from "../../components/InstrumentSelect";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Button } from "@/components/ui/button";
import type { Me } from "../../access";
import { AnalyticsPanel, useAnalyticsTab, type InstrumentFigures } from "../../components/trading/AnalyticsPanel";
import { analyticsContext } from "../../analytics";
import { OrderTicket } from "../../components/trading/OrderTicket";
import { StrategyTicket } from "../../components/trading/StrategyTicket";
import { AlertBanner } from "../../components/trading/AlertBanner";
import { InstrumentHeader, useInstrumentQuote } from "../../components/trading/InstrumentHeader";
import { underlyingRef } from "../../underlyingPrice";
import { OptionsTab } from "../../components/market/OptionsTab";
import { FuturesTab } from "../../components/market/FuturesTab";
import { useDerivatives, type ContractPick } from "../../components/market/DerivativesListing";
import { tabsFor, type MarketTab } from "../../derivatives";
import { OrderBook } from "../../components/market/OrderBook";
import { PriceChart } from "../../components/market/PriceChart";
import { Notice } from "../../components/common";
import { TradesTape } from "../../components/market/TradesTape";
import { useMarketStream } from "../../components/market/useMarketStream";
import { StatusNote, useBookView } from "../../components/market/OrderBook";
import type { Side, StrategyLeg } from "../../components/trading/types";
import type { Market } from "../../strategyModel";

export function TradePage({ me }: { me: Me }) {
  const queryClient = useQueryClient();

  // The order the ticket last put into the system: "View order" opens it in Orders,
  // where its state is followed (Orders and Positions have their own pages).
  const [lastOrderId, setLastOrderId] = useState<string | null>(null);

  // The instrument a trader last clicked in the Watchlist — the full row
  // (id/symbol/venue/name), not just the id: OrderTicket needs the full
  // shape to set BOTH its instrumentId and selectedInstrument (the
  // confirmation modal's label is built from selectedInstrument, not
  // instrumentId). Handed down to OrderTicket as selectedInstrument, which
  // adopts it into its own internal state (see OrderTicket.tsx) — this does
  // not make the ticket's instrument field fully controlled from here.
  const [selectedInstrument, setSelectedInstrument] = useState<{
    id: string;
    symbol: string;
    venue: string;
    name: string;
    side?: Side;
  } | null>(null);

  // Set when the Options tab's Strategy mode opens a strategy ticket — while
  // set, StrategyTicket renders in the order-ticket slot instead of
  // OrderTicket. A single pick (search, Watchlist, a clicked contract) always
  // goes through OrderTicket.
  const [pendingLegs, setPendingLegs] = useState<StrategyLeg[] | null>(null);
  // The model market the legs were picked in: spot, rate, dividend yield, expiry instant.
  const [pendingMarket, setPendingMarket] = useState<Market | null>(null);
  const instrumentId = selectedInstrument ? Number(selectedInstrument.id) : null;
  const stream = useMarketStream(instrumentId);
  const bookView = useBookView(instrumentId, stream.book);
  const quote = useInstrumentQuote(instrumentId, stream);

  // A contract clicked in the Options or Futures tab: it goes on the ticket while the
  // header, chart and book stay on the pick; "← back to <symbol>" clears it.
  const [ticketPick, setTicketPick] = useState<ContractPick | null>(null);

  // The tabs next to the chart follow what the picked instrument has: Options when an
  // options market lists for it, Futures when it is a futures contract (a root search
  // picks the front month).
  const derivatives = useDerivatives(instrumentId);
  const entries = derivatives.data ?? [];
  const tabs: MarketTab[] = tabsFor(entries);
  const [chosenTab, setChosenTab] = useState<MarketTab>("chart");
  const marketTab = tabs.includes(chosenTab) ? chosenTab : "chart";

  // The listing's class (the panel shows funding for a perpetual), dividend yield and funding rates.
  const figures = useQuery<InstrumentFigures>({
    queryKey: ["/instruments", instrumentId, "figures"],
    queryFn: () => api.get<InstrumentFigures>(`/instruments/${instrumentId}/figures`),
    enabled: instrumentId !== null,
    staleTime: 60_000,
  });
  const context = analyticsContext({
    strategyOpen: pendingLegs !== null,
    optionsTab: marketTab === "options",
    instrumentClass: figures.data?.instrument_class ?? null,
  });
  const [analyticsTab, setAnalyticsTab] = useAnalyticsTab(context);
  // The panel's portal target: the Options tab and a strategy ticket render their analytics into it.
  const [slot, setSlot] = useState<HTMLDivElement | null>(null);
  const panelTitle = !selectedInstrument ? "" : context === "strategy" ? "Strategy payoff"
    : context === "options" ? `${selectedInstrument.symbol} options` : selectedInstrument.symbol;

  function pickUnderlying(i: { id: string; symbol: string; venue: string; name: string }) {
    setPendingLegs(null);
    setTicketPick(null);
    setSelectedInstrument(i);
  }

  // A link can open it on one instrument (Positions › Trade: ?instrument=ID&q=SYMBOL).
  // The instrument search finds it by symbol; the id picks the right row.
  const [params, setParams] = useSearchParams();
  const linkedId = params.get("instrument");
  const linkedQ = params.get("q") ?? "";
  useEffect(() => {
    if (!linkedId) return;
    let gone = false;
    api.get<Instrument[]>(`/instruments?limit=50&search=${encodeURIComponent(linkedQ)}`)
      .then((rows) => {
        const i = rows.find((r) => String(r.id) === linkedId);
        if (!gone && i) pickUnderlying({ id: String(i.id), symbol: i.symbol, venue: i.venue, name: i.name });
      })
      .catch(() => { /* the search stays where it was */ })
      .finally(() => { if (!gone) setParams((p) => { p.delete("instrument"); p.delete("q"); return p; }, { replace: true }); });
    return () => { gone = true; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [linkedId, linkedQ]);

  function backToUnderlying() {
    setPendingLegs(null);
    setTicketPick(null);
  }

  function onOrdersSubmitted(latestOrderId: string) {
    setLastOrderId(latestOrderId);
    queryClient.invalidateQueries({ queryKey: ["/orders"] });
  }

  return (
    <>
      <div className="flex flex-col gap-3">
        <AlertBanner me={me} />
        <InstrumentHeader
          quote={quote}
          stream={stream}
          instrument={selectedInstrument}
          onPick={pickUnderlying}
        />
        <TradeLayout
          chart={
            <>
            {selectedInstrument ? (
              <Tabs value={marketTab} onValueChange={(v) => setChosenTab(v as MarketTab)} className="flex h-full flex-col gap-2">
                {tabs.length > 1 && (
                  <TabsList>
                    <TabsTrigger value="chart">Chart</TabsTrigger>
                    {tabs.includes("options") && <TabsTrigger value="options">Options</TabsTrigger>}
                    {tabs.includes("futures") && <TabsTrigger value="futures">Futures</TabsTrigger>}
                  </TabsList>
                )}
                {/* kept mounted while Options shows, so the chart keeps its loaded history */}
                <TabsContent value="chart" forceMount className="min-h-0 flex-1 data-[state=inactive]:hidden">
                  <PriceChart instrumentId={Number(selectedInstrument.id)} stream={stream} portfolioIds={me.portfolios.filter((p) => p.can_view).map((p) => p.portfolio_id)} />
                </TabsContent>
                <TabsContent value="options" className="min-h-0 flex-1">
                  <OptionsTab
                    underlying={{ id: Number(selectedInstrument.id), symbol: selectedInstrument.symbol }}
                    entries={entries}
                    underlyingRef={underlyingRef({
                      bid: stream.book?.bids[0]?.price ?? null,
                      ask: stream.book?.asks[0]?.price ?? null,
                      delayed: stream.book?.delayed ?? false,
                      liveLast: stream.trades[0]?.p ?? null,
                      barClose: stream.bar?.close ?? null,
                      mark: quote.mark,
                    })}
                    stream={stream}
                    onPickContract={(pick) => { setPendingLegs(null); setTicketPick(pick); }}
                    onPickLegs={(legs, market) => { setTicketPick(null); setPendingLegs(legs); setPendingMarket(market); }}
                    analytics={context === "options" ? { slot, tab: analyticsTab } : null}
                  />
                </TabsContent>
                <TabsContent value="futures" className="min-h-0 flex-1">
                  <FuturesTab
                    instrument={{ id: Number(selectedInstrument.id), symbol: selectedInstrument.symbol }}
                    entries={entries}
                    stream={stream}
                    onPickContract={(pick) => { setPendingLegs(null); setTicketPick(pick); }}
                  />
                </TabsContent>
              </Tabs>
            ) : (
              <Notice tone="info">Pick an instrument to see its chart and order book.</Notice>
            )}
            </>
          }
          book={selectedInstrument ? (
            <div className="flex h-full flex-col gap-2 overflow-auto rounded-md border bg-card p-3">
              <StatusNote note={stream.status?.note} />
              <Tabs defaultValue="book">
                <TabsList><TabsTrigger value="book">Order Book</TabsTrigger><TabsTrigger value="trades">Trades</TabsTrigger></TabsList>
                <TabsContent value="book" className="pt-2"><OrderBook stream={stream} view={bookView} /></TabsContent>
                <TabsContent value="trades" className="pt-2"><TradesTape trades={stream.trades} /></TabsContent>
              </Tabs>
            </div>
          ) : null}
          ticket={
        <div className="flex flex-col gap-2">
          {selectedInstrument && (ticketPick || pendingLegs) && (
            <Button variant="ghost" size="sm" className="self-start" onClick={backToUnderlying}>
              ← back to {selectedInstrument.symbol}
            </Button>
          )}
          {pendingLegs && (
            // Keyed by the strategy's own legs so a new "Open strategy ticket"
            // mounts a fresh ticket (fresh order ids, fresh per-leg status)
            // instead of reusing one still showing a previous attempt's
            // results. The ticket itself decides when it's done — it stays
            // mounted after submit so the trader can read every leg's real
            // outcome; only its own "Close" button (onCancel) dismisses it.
            <StrategyTicket
              key={pendingLegs.map((l) => l.instrumentId + l.side).join(",")}
              portfolios={me.portfolios}
              legs={pendingLegs}
              market={pendingMarket}
              onCancel={() => setPendingLegs(null)}
              payoffSlot={context === "strategy" ? slot : null}
              onSubmitted={(orderIds) => {
                if (orderIds.length > 0) onOrdersSubmitted(orderIds[orderIds.length - 1]);
              }}
            />
          )}
          {/* hidden, not unmounted, behind a strategy: "← back to" finds the ticket as it was */}
          <div className={pendingLegs ? "hidden" : undefined}>
            <OrderTicket
              portfolios={me.portfolios}
              selectedWatchlistInstrument={ticketPick ?? selectedInstrument}
              onSubmitted={onOrdersSubmitted}
            />
          </div>
          {lastOrderId && (
            <Link to={`/orders?q=${encodeURIComponent(lastOrderId)}`} className="self-start text-sm underline-offset-2 hover:underline">
              View order →
            </Link>
          )}
        </div>
          }
          bottom={selectedInstrument ? (
            <AnalyticsPanel
              // keyed by context, so the portal target is a fresh element when the content's owner changes
              key={context}
              context={context}
              title={panelTitle}
              tab={analyticsTab}
              onTab={setAnalyticsTab}
              onSlot={setSlot}
              instrumentId={Number(selectedInstrument.id)}
              quote={quote.quote}
              figures={figures.data}
            />
          ) : null}
        />
      </div>
    </>
  );
}

/** True at Tailwind's `lg` width and up, where the trade screen splits into resizable panels. */
function useWide(): boolean {
  const q = "(min-width: 1024px)";
  const [wide, setWide] = useState(() => typeof window !== "undefined" && window.matchMedia(q).matches);
  useEffect(() => {
    const m = window.matchMedia(q);
    const on = () => setWide(m.matches);
    m.addEventListener("change", on);
    return () => m.removeEventListener("change", on);
  }, []);
  return wide;
}

/**
 * Left: chart over the analytics panel; right: order book over the ticket, full
 * height. On wide screens the chart/tabs split (left column only) and the left/right split
 * have drag handles, remembered per browser; narrow screens stack.
 */
function TradeLayout({ chart, book, ticket, bottom }: { chart: ReactNode; book: ReactNode; ticket: ReactNode; bottom: ReactNode }) {
  const wide = useWide();
  const row = useDefaultLayout({ id: "trade-row", panelIds: ["left", "side"] });
  const left = useDefaultLayout({ id: "trade-left", panelIds: ["chart", "bottom"] });
  if (!wide) {
    return (
      <>
        <div className="h-[420px] min-w-0">{chart}</div>
        {ticket}
        {book}
        {bottom}
      </>
    );
  }
  return (
    // Tall enough for a readable book plus the whole ticket, so the side column never scrolls.
    <ResizablePanelGroup orientation="horizontal" className="h-[calc(100svh-11rem)] min-h-[780px]"
      defaultLayout={row.defaultLayout} onLayoutChanged={row.onLayoutChanged}>
      <ResizablePanel id="side" defaultSize="30" minSize={300} className="pr-1.5">
        <div className="flex h-full flex-col gap-3">
          <div className="shrink-0">{ticket}</div>
          <div className="min-h-[300px] flex-1 overflow-hidden">{book}</div>
        </div>
      </ResizablePanel>
      <ResizableHandle withHandle />
      <ResizablePanel id="left" defaultSize="70" minSize="30" className="pl-1.5">
        <ResizablePanelGroup orientation="vertical" defaultLayout={left.defaultLayout} onLayoutChanged={left.onLayoutChanged}>
          <ResizablePanel id="chart" defaultSize="62" minSize={280} className="pb-1.5">{chart}</ResizablePanel>
          <ResizableHandle withHandle />
          <ResizablePanel id="bottom" defaultSize="38" minSize={140} className="overflow-auto pt-3">{bottom}</ResizablePanel>
        </ResizablePanelGroup>
      </ResizablePanel>
    </ResizablePanelGroup>
  );
}
