import { useCallback, useEffect, useReducer, useState } from "react";
import { API_BASE, api } from "../../api/client";
import type { Candle } from "../../marketData";
import { emptyStream, openMarketStream, reduceFrame, type MarketFrame, type MarketSocket, type StreamState } from "../../marketStream";

type Tagged = { id: number | null; state: StreamState };
type Action = { id: number; frame: MarketFrame } | { id: number | null; reset: true };

const reduce = (t: Tagged, a: Action): Tagged =>
  "reset" in a ? { id: a.id, state: emptyStream() } : a.id !== t.id ? t : { id: t.id, state: reduceFrame(t.state, a.frame) };

/** The stream's state plus `watch`, which picks the contracts (an options chain's visible rows) to get quotes for. */
export type LiveStream = StreamState & { watch: (ids: number[]) => void };

/** Live status, book, trades (<= 50, newest first), live 1m bar and watched quotes for one listing. */
export function useMarketStream(instrumentId: number | null): LiveStream {
  const [tagged, dispatch] = useReducer(reduce, { id: null, state: emptyStream() });
  const [socket, setSocket] = useState<MarketSocket | null>(null);
  useEffect(() => {
    dispatch({ id: instrumentId, reset: true });
    setSocket(null);
    if (instrumentId === null) return;
    const s = openMarketStream(instrumentId, (frame) => dispatch({ id: instrumentId, frame }), API_BASE);
    setSocket(s);
    return () => s.close();
  }, [instrumentId]);
  // a new function per socket, so a watcher's effect re-sends its ids to a new listing's socket
  const watch = useCallback((ids: number[]) => socket?.watch(ids), [socket]);
  // never show the previous listing's data for a render
  const state = tagged.id === instrumentId ? tagged.state : emptyStream();
  return { ...state, watch };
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
