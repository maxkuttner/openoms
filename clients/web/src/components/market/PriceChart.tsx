import { useEffect, useRef, useState } from "react";
import {
  AreaSeries, CandlestickSeries, ColorType, CrosshairMode, HistogramSeries, LineSeries, createChart,
  type IChartApi, type UTCTimestamp,
} from "lightweight-charts";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { useQuery } from "@tanstack/react-query";
import { depthPoints, movingAverage, type DepthPoint, type Timeframe } from "../../marketData";
import type { StreamState } from "../../marketStream";
import { cssVar } from "./useMarketTick";
import { fetchBars } from "./useMarketStream";
import { useTheme } from "../../theme";

const TIMEFRAMES: Timeframe[] = ["1m", "5m", "1h", "4h", "1d"];
const CANDLES = 300;
const MA_PERIOD = 20;
type View = "price" | "depth";

/** Candles + volume + MA, or the depth curve, drawn with TradingView Lightweight Charts. */
export function PriceChart({ instrumentId, stream }: { instrumentId: number; stream: StreamState }) {
  const box = useRef<HTMLDivElement>(null);
  const chart = useRef<IChartApi | null>(null);
  const [tf, setTf] = useState<Timeframe>("1h");
  const [view, setView] = useState<View>("price");
  const bars = useQuery({
    queryKey: ["/market/bars", instrumentId, tf],
    queryFn: () => fetchBars(instrumentId, tf === "1d" ? "1D" : tf, undefined, CANDLES),
  });
  const candlesData = bars.data?.bars;
  const book = stream.book;
  const theme = useTheme(); // the chart reads colours once; rebuild on a theme change
  const streamBar = useRef(stream.bar);
  streamBar.current = stream.bar;
  const streamBook = useRef(book);
  streamBook.current = book;
  const live = useRef<(() => void) | null>(null);

  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const buy = cssVar("--buy");
    const sell = cssVar("--sell");
    const c = createChart(el, {
      autoSize: true,
      layout: { background: { type: ColorType.Solid, color: "transparent" }, textColor: cssVar("--muted-foreground"), attributionLogo: true },
      grid: { vertLines: { color: cssVar("--border-subtle") }, horzLines: { color: cssVar("--border-subtle") } },
      rightPriceScale: { borderColor: cssVar("--border") },
      timeScale: { borderColor: cssVar("--border"), timeVisible: view === "price" && tf !== "1d" },
      crosshair: { mode: CrosshairMode.Normal },
    });
    chart.current = c;
    live.current = null;

    if (view === "price") {
      const candles = candlesData ?? [];
      const time = (t: number) => t as UTCTimestamp;
      const price = c.addSeries(CandlestickSeries, {
        upColor: buy, downColor: sell, borderUpColor: buy, borderDownColor: sell, wickUpColor: buy, wickDownColor: sell,
      });
      price.setData(candles.map((k) => ({ time: time(k.time), open: k.open, high: k.high, low: k.low, close: k.close })));
      const volume = c.addSeries(HistogramSeries, { priceScaleId: "volume", priceFormat: { type: "volume" } });
      c.priceScale("volume").applyOptions({ scaleMargins: { top: 0.8, bottom: 0 } });
      volume.setData(candles.map((k) => ({ time: time(k.time), value: k.volume, color: (k.close >= k.open ? buy : sell) + "66" })));
      const ma = movingAverage(candles.map((k) => k.close), MA_PERIOD);
      c.addSeries(LineSeries, { color: cssVar("--warn"), lineWidth: 1, priceLineVisible: false, lastValueVisible: false })
        .setData(candles.flatMap((k, i) => (ma[i] === null ? [] : [{ time: time(k.time), value: ma[i]! }])));
      const last = candles[candles.length - 1];
      live.current = () => {
        const b = streamBar.current;
        if (!b) return;
        // the live bar is a 1m candle: it replaces the 1m series' bar (shown even with no history),
        // and moves the close of whichever larger candle is open. Lightweight Charts throws on
        // an update older than the last point, so such a bar is ignored.
        if (tf === "1m") {
          if (!last || b.time >= last.time) price.update({ time: time(b.time), open: b.open, high: b.high, low: b.low, close: b.close });
        } else if (last) price.update({ time: time(last.time), open: last.open, high: Math.max(last.high, b.close), low: Math.min(last.low, b.close), close: b.close });
      };
    } else {
      // Depth: cumulative size against price, bids left of mid, asks right. The x axis is a
      // rank (one step per level) so any tick size stays distinct; labels look the price up.
      const priceAt = new Map<number, number>();
      const label = (x: number) => {
        const p = priceAt.get(x);
        return p === undefined ? "" : p.toLocaleString(undefined, { maximumSignificantDigits: 6 });
      };
      c.applyOptions({ localization: { timeFormatter: label }, timeScale: { tickMarkFormatter: label } });
      const bidSeries = c.addSeries(AreaSeries, { lineColor: buy, topColor: buy + "55", bottomColor: buy + "08", lineWidth: 2 });
      const askSeries = c.addSeries(AreaSeries, { lineColor: sell, topColor: sell + "55", bottomColor: sell + "08", lineWidth: 2 });
      const put = () => {
        const { bids, asks } = depthPoints(streamBook.current ?? { bids: [], asks: [] });
        priceAt.clear();
        for (const p of [...bids, ...asks]) priceAt.set(p.x, p.price);
        const pt = (p: DepthPoint) => ({ time: p.x as UTCTimestamp, value: p.total });
        bidSeries.setData(bids.map(pt));
        askSeries.setData(asks.map(pt));
      };
      put();
      c.timeScale().fitContent();
      live.current = put;
    }
    return () => { c.remove(); chart.current = null; live.current = null; };
  }, [candlesData, tf, view, theme]);

  useEffect(() => { live.current?.(); }, [stream.bar, book]);

  return (
    <div className="flex h-full flex-col rounded-md border bg-card">
      <div className="flex flex-wrap items-center gap-2 border-b px-2.5 py-2">
        {view === "price" && (
          <Tabs value={tf} onValueChange={(v) => setTf(v as Timeframe)}>
            <TabsList>{TIMEFRAMES.map((t) => <TabsTrigger key={t} value={t}>{t}</TabsTrigger>)}</TabsList>
          </Tabs>
        )}
        <span className="text-xs text-warn">MA({MA_PERIOD})</span>
        <div className="ml-auto flex items-center gap-2">
          <Tabs value={view} onValueChange={(v) => setView(v as View)}>
            <TabsList><TabsTrigger value="price">Price</TabsTrigger><TabsTrigger value="depth">Depth</TabsTrigger></TabsList>
          </Tabs>
        </div>
      </div>
      {view === "price" && bars.data && bars.data.bars.length === 0 && (
        <p className="px-3 py-2 text-xs text-muted-foreground">{bars.data.note ?? "No bar history from this source"}</p>
      )}
      <div ref={box} className="min-h-0 flex-1" aria-label={view === "price" ? "Price chart" : "Depth chart"} role="img" />
    </div>
  );
}
