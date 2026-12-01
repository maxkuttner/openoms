import { useEffect, useRef, useState } from "react";
import {
  CandlestickSeries, ColorType, CrosshairMode, HistogramSeries, LineSeries, LineStyle, createChart,
  type IChartApi, type IPriceLine, type ISeriesApi, type UTCTimestamp,
} from "lightweight-charts";
import { ChevronDown } from "lucide-react";
import { useQueries, useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { api } from "../../api/client";
import { useLive } from "../../api/liveUpdates";
import { positionsRefetchMs } from "../../api/liveUpdatesCore";
import type { BlotterRow } from "../../api/types";
import {
  FAVOURITE_SIZES, MORE_SIZES, foldLive, mergeOlder, orderLines, positionLine, utcDay, type BarSize, type Live,
} from "../../chartBars";
import { ema, sma, vwap } from "../../indicators";
import type { Candle } from "../../marketData";
import type { StreamState } from "../../marketStream";
import type { PositionRow } from "../../positions";
import { useTheme } from "../../theme";
import { cssVar } from "./useMarketTick";
import { fetchBars } from "./useMarketStream";

const PAGE = 500;
const PERIOD = 20;
const NO_LIVE: Live = { bucket: -1, minutes: new Map() };
const time = (t: number) => t as UTCTimestamp;

type Handles = {
  chart: IChartApi;
  price: ISeriesApi<"Candlestick">;
  volume: ISeriesApi<"Histogram">;
  ma: ISeriesApi<"Line">;
  ema: ISeriesApi<"Line">;
  vwap: ISeriesApi<"Line">;
};

const lineData = (candles: Candle[], values: (number | null)[]) =>
  candles.flatMap((k, i) => (values[i] === null ? [] : [{ time: time(k.time), value: values[i]! }]));

/** Indicator values of every candle. VWAP restarts each UTC day: the cockpit carries no venue calendar. */
const indicators = (candles: Candle[]) => ({
  ma: sma(candles.map((k) => k.close), PERIOD),
  ema: ema(candles.map((k) => k.close), PERIOD),
  vwap: vwap(candles, utcDay),
});

/** Candles + volume + MA/EMA/VWAP with stored history, live bar and order lines (TradingView Lightweight Charts). */
export function PriceChart({ instrumentId, stream, portfolioIds }: { instrumentId: number; stream: StreamState; portfolioIds: string[] }) {
  const box = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState<BarSize>("1h");
  const [on, setOn] = useState({ ma: true, ema: false, vwap: false });
  const [h, setH] = useState<Handles | null>(null);
  const [hover, setHover] = useState<Candle | null>(null);
  const theme = useTheme(); // the chart reads colours once; rebuild on a theme change
  const live = useLive();

  const bars = useQuery({
    queryKey: ["/market/bars", instrumentId, size],
    queryFn: () => fetchBars(instrumentId, size, undefined, PAGE),
    staleTime: 60_000,
    refetchOnWindowFocus: false,
  });

  // Order lines: this listing's open limit orders, and the position's average entry.
  const orders = useQuery<BlotterRow[]>({
    queryKey: ["/orders", { limit: 200, scope: "chart" }],
    queryFn: () => api.get<BlotterRow[]>("/orders?limit=200"),
    refetchInterval: live ? false : 2000,
  });
  const positions = useQueries({
    queries: portfolioIds.map((id) => ({
      queryKey: ["/portfolios", id, "positions"],
      queryFn: () => api.get<PositionRow[]>(`/portfolios/${id}/positions`),
      refetchInterval: positionsRefetchMs(live),
    })),
  });
  const lines = orderLines(orders.data ?? [], instrumentId);
  const entry = positionLine(positions.flatMap((q) => q.data ?? []), instrumentId);
  const linesKey = JSON.stringify([lines, entry]);

  // The loaded candles (oldest first) and live-fold state, outside React: updated bar by bar.
  const hist = useRef<Candle[]>([]);
  const liveState = useRef<Live>(NO_LIVE);
  const paging = useRef({ busy: false, done: false });
  const byTime = useRef(new Map<number, Candle>());
  const sizeRef = useRef(size);
  sizeRef.current = size;

  // One chart per listing, size and theme: zoom and scroll survive data refreshes.
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const buy = cssVar("--buy");
    const sell = cssVar("--sell");
    const chart = createChart(el, {
      autoSize: true,
      layout: { background: { type: ColorType.Solid, color: "transparent" }, textColor: cssVar("--muted-foreground"), attributionLogo: true },
      grid: { vertLines: { color: cssVar("--border-subtle") }, horzLines: { color: cssVar("--border-subtle") } },
      rightPriceScale: { borderColor: cssVar("--border") },
      timeScale: { borderColor: cssVar("--border"), timeVisible: !["1D", "3D", "1W", "1M"].includes(size) },
      crosshair: { mode: CrosshairMode.Normal },
    });
    const price = chart.addSeries(CandlestickSeries, {
      upColor: buy, downColor: sell, borderUpColor: buy, borderDownColor: sell, wickUpColor: buy, wickDownColor: sell,
    });
    const volume = chart.addSeries(HistogramSeries, { priceScaleId: "volume", priceFormat: { type: "volume" } });
    chart.priceScale("volume").applyOptions({ scaleMargins: { top: 0.8, bottom: 0 } });
    const line = (color: string) => chart.addSeries(LineSeries, { color, lineWidth: 1, priceLineVisible: false, lastValueVisible: false });
    const handles: Handles = { chart, price, volume, ma: line(cssVar("--warn")), ema: line(cssVar("--buy")), vwap: line(cssVar("--sell")) };

    chart.subscribeCrosshairMove((p) => {
      setHover(p.time === undefined ? null : byTime.current.get(p.time as number) ?? null);
    });
    // Reaching the left edge loads the next older page, then keeps the view where it was.
    chart.timeScale().subscribeVisibleLogicalRangeChange((range) => {
      const pg = paging.current;
      const first = hist.current[0];
      if (!range || range.from > 5 || pg.busy || pg.done || !first) return;
      pg.busy = true;
      fetchBars(instrumentId, size, first.time, PAGE)
        .then((older) => {
          if (sizeRef.current !== size || hist.current[0] !== first) return;
          const merged = mergeOlder(hist.current, older.bars);
          if (merged.added === 0) { pg.done = true; return; }
          const view = chart.timeScale().getVisibleLogicalRange();
          hist.current = merged.bars;
          draw(handles);
          if (view) chart.timeScale().setVisibleLogicalRange({ from: view.from + merged.added, to: view.to + merged.added });
        })
        .catch(() => {})
        .finally(() => { pg.busy = false; });
    });
    setH(handles);
    return () => { chart.remove(); setH(null); setHover(null); };

    function draw(x: Handles) {
      const c = hist.current;
      byTime.current = new Map(c.map((k) => [k.time, k]));
      x.price.setData(c.map((k) => ({ time: time(k.time), open: k.open, high: k.high, low: k.low, close: k.close })));
      x.volume.setData(c.map((k) => ({ time: time(k.time), value: k.volume, color: (k.close >= k.open ? buy : sell) + "66" })));
      const v = indicators(c);
      x.ma.setData(lineData(c, v.ma));
      x.ema.setData(lineData(c, v.ema));
      x.vwap.setData(lineData(c, v.vwap));
    }
  }, [instrumentId, size, theme]);

  // History: replaces the series on a (re)load; a fresh listing or size starts at the newest bars.
  useEffect(() => {
    if (!h || !bars.data) return;
    hist.current = bars.data.bars;
    liveState.current = NO_LIVE;
    paging.current = { busy: false, done: false };
    const c = hist.current;
    byTime.current = new Map(c.map((k) => [k.time, k]));
    const buy = cssVar("--buy");
    const sell = cssVar("--sell");
    h.price.setData(c.map((k) => ({ time: time(k.time), open: k.open, high: k.high, low: k.low, close: k.close })));
    h.volume.setData(c.map((k) => ({ time: time(k.time), value: k.volume, color: (k.close >= k.open ? buy : sell) + "66" })));
    const v = indicators(c);
    h.ma.setData(lineData(c, v.ma));
    h.ema.setData(lineData(c, v.ema));
    h.vwap.setData(lineData(c, v.vwap));
  }, [h, bars.data]);

  // Live: the stream's 1m bar, aggregated into the selected size, updates or appends the last candle.
  useEffect(() => {
    const bar = stream.bar;
    if (!h || !bar || !bars.data) return;
    const c = hist.current;
    const r = foldLive(c[c.length - 1], liveState.current, bar, size);
    if (!r) return;
    liveState.current = r.live;
    const k = r.candle;
    if (c.length && c[c.length - 1].time === k.time) c[c.length - 1] = k; else c.push(k);
    byTime.current.set(k.time, k);
    h.price.update({ time: time(k.time), open: k.open, high: k.high, low: k.low, close: k.close });
    h.volume.update({ time: time(k.time), value: k.volume, color: (k.close >= k.open ? cssVar("--buy") : cssVar("--sell")) + "66" });
    const v = indicators(c);
    const i = c.length - 1;
    if (v.ma[i] !== null) h.ma.update({ time: time(k.time), value: v.ma[i]! });
    if (v.ema[i] !== null) h.ema.update({ time: time(k.time), value: v.ema[i]! });
    if (v.vwap[i] !== null) h.vwap.update({ time: time(k.time), value: v.vwap[i]! });
  }, [h, bars.data, stream.bar, size]);

  useEffect(() => {
    h?.ma.applyOptions({ visible: on.ma });
    h?.ema.applyOptions({ visible: on.ema });
    h?.vwap.applyOptions({ visible: on.vwap });
  }, [h, on]);

  // Order lines (display only): dashed per open order, solid for the position's average entry.
  useEffect(() => {
    if (!h) return;
    const made: IPriceLine[] = [];
    const style = (color: string, title: string, price: number, lineStyle: LineStyle) =>
      made.push(h.price.createPriceLine({ price, color, lineWidth: 1, lineStyle, axisLabelVisible: true, title }));
    for (const o of lines) style(cssVar(o.side === "sell" ? "--sell" : "--buy"), o.title, o.price, LineStyle.Dashed);
    if (entry) style(cssVar("--foreground"), entry.title, entry.price, LineStyle.Solid);
    return () => { for (const l of made) h.price.removePriceLine(l); };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [h, linesKey, theme]);

  const shown = hover ?? stream.bar ?? hist.current[hist.current.length - 1] ?? null;
  const noHistory = bars.data && (bars.data.bars.length === 0 || bars.data.note);

  return (
    <div className="flex h-full flex-col rounded-md border bg-card">
      <div className="flex flex-wrap items-center gap-2 border-b px-2.5 py-2">
        <Tabs value={(FAVOURITE_SIZES as readonly string[]).includes(size) ? size : ""} onValueChange={(v) => setSize(v as BarSize)}>
          <TabsList>{FAVOURITE_SIZES.map((s) => <TabsTrigger key={s} value={s}>{s}</TabsTrigger>)}</TabsList>
        </Tabs>
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button variant={(MORE_SIZES as readonly string[]).includes(size) ? "secondary" : "ghost"} size="sm" aria-label="More bar sizes">
              {(MORE_SIZES as readonly string[]).includes(size) ? size : "More"}<ChevronDown className="size-3" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent>
            {MORE_SIZES.map((s) => <DropdownMenuItem key={s} onSelect={() => setSize(s)}>{s}</DropdownMenuItem>)}
          </DropdownMenuContent>
        </DropdownMenu>
        <div className="ml-auto flex items-center gap-1">
          {([["ma", `MA(${PERIOD})`, "text-warn"], ["ema", `EMA(${PERIOD})`, "text-buy"], ["vwap", "VWAP", "text-sell"]] as const).map(([k, label, tone]) => (
            <Button key={k} size="sm" variant={on[k] ? "secondary" : "ghost"} className={on[k] ? tone : "text-muted-foreground"}
              aria-pressed={on[k]} onClick={() => setOn((s) => ({ ...s, [k]: !s[k] }))}>{label}</Button>
          ))}
        </div>
      </div>
      {shown && (
        <p className="px-3 pt-1.5 font-mono text-xs text-muted-foreground">
          O {shown.open} H {shown.high} L {shown.low} C {shown.close} V {shown.volume}
          {shown.origin && <> · {shown.origin}</>}{shown.product && <> · {shown.product}</>}
        </p>
      )}
      {noHistory && <p className="px-3 py-2 text-xs text-muted-foreground">No bar history from this source</p>}
      <div ref={box} className="min-h-0 flex-1" aria-label="Price chart" role="img" />
    </div>
  );
}
