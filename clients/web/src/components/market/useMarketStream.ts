import { useEffect, useReducer } from "react";
import { API_BASE, api } from "../../api/client";
import type { Candle } from "../../marketData";
import { emptyStream, openMarketStream, reduceFrame, type MarketFrame, type StreamState } from "../../marketStream";

type Tagged = { id: number | null; state: StreamState };
type Action = { id: number; frame: MarketFrame } | { id: number | null; reset: true };

const reduce = (t: Tagged, a: Action): Tagged =>
  "reset" in a ? { id: a.id, state: emptyStream() } : a.id !== t.id ? t : { id: t.id, state: reduceFrame(t.state, a.frame) };

/** Live status, book, trades (<= 50, newest first) and live 1m bar for one listing. */
export function useMarketStream(instrumentId: number | null): StreamState {
  const [tagged, dispatch] = useReducer(reduce, { id: null, state: emptyStream() });
  useEffect(() => {
    dispatch({ id: instrumentId, reset: true });
    if (instrumentId === null) return;
    return openMarketStream(instrumentId, (frame) => dispatch({ id: instrumentId, frame }), API_BASE);
  }, [instrumentId]);
  // never show the previous listing's data for a render
  return tagged.id === instrumentId ? tagged.state : emptyStream();
}

type BarRow = { t: number; o: number; h: number; l: number; c: number; v?: number | null; origin?: string; product?: string };

/** Stored candle history, oldest first, with the server's note when there is none. */
export async function fetchBars(instrumentId: number, size: string, to?: number, limit?: number): Promise<{ bars: Candle[]; note: string | null }> {
  const q = new URLSearchParams({ instrument_id: String(instrumentId), size });
  if (to !== undefined) q.set("to", String(to));
  if (limit !== undefined) q.set("limit", String(limit));
  const r = await api.get<{ bars: BarRow[]; note?: string | null }>(`/market/bars?${q}`);
  return {
    bars: r.bars.map((b) => ({ time: b.t, open: b.o, high: b.h, low: b.l, close: b.c, volume: b.v ?? 0, origin: b.origin, product: b.product })),
    note: r.note ?? null,
  };
}
