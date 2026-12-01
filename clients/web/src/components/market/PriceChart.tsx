import { useEffect, useMemo, useRef, useState } from "react";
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
  FAVOURITE_SIZES, MORE_SIZES, foldLive, mergeNewest, mergeOlder, orderLines, positionLines, reloadOnReconnect, sessionDate, sessionKey,
  type BarSize, type Live,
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
  /** `instrumentId|size` this chart was built for. */
  key: string;
  chart: IChartApi;
  price: ISeriesApi<"Candlestick">;
  volume: ISeriesApi<"Histogram">;
  ma: ISeriesApi<"Line">;
  ema: ISeriesApi<"Line">;
  vwap: ISeriesApi<"Line">;
};

const lineData = (candles: Candle[], values: (number | null)[]) =>
  candles.flatMap((k, i) => (values[i] === null ? [] : [{ time: time(k.time), value: values[i]! }]));

/** Indicator values of every candle. VWAP restarts at each venue session open (UTC day without a session). */
const indicators = (candles: Candle[], session: (t: number) => number) => ({
  ma: sma(candles.map((k) => k.close), PERIOD),
  ema: ema(candles.map((k) => k.close), PERIOD),
  vwap: vwap(candles, session),
});

const volumeColor = (k: Candle) => (k.close >= k.open ? cssVar("--buy") : cssVar("--sell")) + "66";

/** Replace every series with `c` (zoom and scroll are kept by the chart). */
function paint(x: Handles, c: Candle[], session: (t: number) => number) {
  x.price.setData(c.map((k) => ({ time: time(k.time), open: k.open, high: k.high, low: k.low, close: k.close })));
  x.volume.setData(c.map((k) => ({ time: time(k.time), value: k.volume, color: volumeColor(k) })));
  const v = indicators(c, session);
  x.ma.setData(lineData(c, v.ma));
  x.ema.setData(lineData(c, v.ema));
  x.vwap.setData(lineData(c, v.vwap));
}

/** Candles + volume + MA/EMA/VWAP with stored history, live bar and order lines (TradingView Lightweight Charts). */
export function PriceChart({ instrumentId, stream, portfolioIds }: { instrumentId: number; stream: StreamState; portfolioIds: string[] }) {
  const box = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState<BarSize>("1h");
  const [on, setOn] = useState({ ma: true, ema: false, vwap: false });
  const [h, setH] = useState<Handles | null>(null);
  const [hover, setHover] = useState<Candle | null>(null);
  const theme = useTheme(); // the chart reads colours once; rebuild on a theme change
  const live = useLive();
  const key = `${instrumentId}|${size}`;
  const session = stream.status?.session ?? null;
  const sessionFn = useMemo(() => sessionKey(session), [session?.tz, session?.open]); // eslint-disable-line react-hooks/exhaustive-deps
  const dayFn = useMemo(() => sessionDate(session), [session?.tz, session?.open, session?.close]); // eslint-disable-line react-hooks/exhaustive-deps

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
  const entries = positionLines(positions.flatMap((q) => q.data ?? []), instrumentId);
  const linesKey = JSON.stringify([lines, entries]);

  // The loaded candles (oldest first, our own copy) and live-fold state, outside React: updated bar by bar.
  const hist = useRef<Candle[]>([]);
  const histKey = useRef<string | null>(null); // the listing+size `hist` belongs to
  const liveState = useRef<Live>(NO_LIVE);
  const paging = useRef({ busy: false, done: false });
  const byTime = useRef(new Map<number, Candle>());
  const keyRef = useRef(key);
  keyRef.current = key;
  const sessionRef = useRef(sessionFn);
  sessionRef.current = sessionFn;
  /** The candle open time history was last reloaded for (a new daily candle reloads once). */
  const reloadedFor = useRef<number | null>(null);

  // One chart per listing, size and theme: zoom and scroll survive data refreshes.
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    if (histKey.current !== key) {
      hist.current = [];
      histKey.current = null;
      liveState.current = NO_LIVE;
      paging.current = { busy: false, done: false };
      byTime.current = new Map();
      reloadedFor.current = null;
    }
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
    const handles: Handles = { key, chart, price, volume, ma: line(cssVar("--warn")), ema: line(cssVar("--buy")), vwap: line(cssVar("--sell")) };

    chart.subscribeCrosshairMove((p) => {
      setHover(p.time === undefined ? null : byTime.current.get(p.time as number) ?? null);
    });
    // Reaching the left edge loads the next older page, then keeps the view where it was.
    chart.timeScale().subscribeVisibleLogicalRangeChange((range) => {
      const pg = paging.current;
      const first = hist.current[0];
      if (!range || range.from > 5 || pg.busy || pg.done || !first || histKey.current !== key) return;
      pg.busy = true;
      fetchBars(instrumentId, size, first.time, PAGE)
        .then((older) => {
          if (keyRef.current !== key || histKey.current !== key || hist.current[0] !== first) return;
          const merged = mergeOlder(hist.current, older.bars);
          if (merged.added === 0) { pg.done = true; return; }
          const view = chart.timeScale().getVisibleLogicalRange();
          hist.current = merged.bars;
          byTime.current = new Map(merged.bars.map((k) => [k.time, k]));
          paint(handles, merged.bars, sessionRef.current);
          if (view) chart.timeScale().setVisibleLogicalRange({ from: view.from + merged.added, to: view.to + merged.added });
        })
        .catch(() => {})
        .finally(() => { pg.busy = false; });
    });
    setH(handles);
    return () => { chart.remove(); setH(null); setHover(null); };
  }, [key, theme]); // eslint-disable-line react-hooks/exhaustive-deps

  // History: a fresh listing or size starts from the newest page; a reload or theme rebuild keeps the older pages already loaded.
  useEffect(() => {
    if (!h || h.key !== key || !bars.data) return;
    const fresh = [...bars.data.bars]; // a copy: the query cache is never mutated
    hist.current = histKey.current === key ? mergeNewest(hist.current, fresh) : fresh;
    if (histKey.current !== key) {
      histKey.current = key;
      liveState.current = NO_LIVE;
      paging.current = { busy: false, done: false };
    }
    byTime.current = new Map(hist.current.map((k) => [k.time, k]));
    paint(h, hist.current, sessionRef.current);
  }, [h, key, bars.data]);

  // A session arriving (or changing) restarts VWAP at the right opens.
  useEffect(() => {
    if (!h || h.key !== key || histKey.current !== key) return;
    h.vwap.setData(lineData(hist.current, vwap(hist.current, sessionFn)));
  }, [h, key, sessionFn]);

  // A reopened socket missed minutes (sleep, network): reload the newest page; older pages stay.
  const { refetch } = bars;
  useEffect(() => {
    if (reloadOnReconnect(stream.opens)) void refetch();
  }, [stream.opens, refetch]);

  // Live: the stream's 1m bar, aggregated into the selected size, updates or appends the last candle.
  useEffect(() => {
    const bar = stream.bar;
    if (!h || h.key !== key || !bar || histKey.current !== key) return;
    const c = hist.current;
    const r = foldLive(c[c.length - 1], liveState.current, bar, size, dayFn);
    if (!r) return;
    liveState.current = r.live;
    // A new day, week or month: the one before has closed, so its final venue bar is reloaded (once).
    if (r.opened && ["1D", "3D", "1W", "1M"].includes(size) && reloadedFor.current !== r.candle.time) {
      reloadedFor.current = r.candle.time;
      void refetch();
    }
    const k = r.candle;
    if (c.length && c[c.length - 1].time === k.time) c[c.length - 1] = k; else c.push(k);
    byTime.current.set(k.time, k);
    h.price.update({ time: time(k.time), open: k.open, high: k.high, low: k.low, close: k.close });
    h.volume.update({ time: time(k.time), value: k.volume, color: volumeColor(k) });
    const v = indicators(c, sessionFn);
    const i = c.length - 1;
    if (v.ma[i] !== null) h.ma.update({ time: time(k.time), value: v.ma[i]! });
    if (v.ema[i] !== null) h.ema.update({ time: time(k.time), value: v.ema[i]! });
    if (v.vwap[i] !== null) h.vwap.update({ time: time(k.time), value: v.vwap[i]! });
  }, [h, key, bars.data, stream.bar, size, sessionFn, dayFn, refetch]);

  useEffect(() => {
    if (!h) return;
    h.ma.applyOptions({ visible: on.ma });
    h.ema.applyOptions({ visible: on.ema });
    h.vwap.applyOptions({ visible: on.vwap });
  }, [h, on]);

  // Order lines (display only): dashed per open order, solid per position average entry.
  useEffect(() => {
    if (!h) return;
    const made: IPriceLine[] = [];
    const add = (color: string, title: string, price: number, lineStyle: LineStyle) =>
      made.push(h.price.createPriceLine({ price, color, lineWidth: 1, lineStyle, axisLabelVisible: true, title }));
    for (const o of lines) add(cssVar(o.side === "sell" ? "--sell" : "--buy"), o.title, o.price, LineStyle.Dashed);
    for (const e of entries) add(cssVar("--foreground"), e.title, e.price, LineStyle.Solid);
    return () => {
      // the chart may already be removed (listing, size or theme changed): its lines went with it
      for (const l of made) { try { h.price.removePriceLine(l); } catch { /* disposed */ } }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [h, linesKey]);

  const shown = hover ?? hist.current[hist.current.length - 1] ?? null; // the displayed size's candle, not the raw 1m bar
  // Only the server says a listing has no history (no product offers it); an empty answer alone may just be not fetched yet.
  const noHistory = bars.data?.note && hist.current.length === 0 && bars.data.bars.length === 0 ? bars.data.note : null;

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
      {noHistory && <p className="px-3 py-2 text-xs text-muted-foreground">{noHistory}</p>}
      <div ref={box} className="min-h-0 flex-1" aria-label="Price chart" role="img" />
    </div>
  );
}
