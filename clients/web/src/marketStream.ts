// The live market stream (GET /market/stream): frame types, a reducer for the
// client state, and a socket with the same watchdog/backoff as /updates.
// Free of React and the API client so `node --test` can load it.
import { reconnectDelayMs, WATCHDOG_MS } from "./api/liveUpdatesCore.ts";
import type { Book, Candle } from "./marketData.ts";

export type ProductStatus = { code: string; label: string; rank: number; bars: string[]; trades: boolean; depth: number; delayed: boolean };
/** The venue's session in its own time zone (IANA, `HH:MM`); close before open crosses midnight. */
export type Session = { tz: string; open: string; close: string };
export type TradeItem = { p: number; s: number; side: string | null; t: number };
export type MarketFrame =
  | { type: "status"; products: ProductStatus[]; note: string | null; session?: Session | null }
  | { type: "book"; bids: [number, number][]; asks: [number, number][]; top_only: boolean; delayed: boolean; ts: number }
  | { type: "trades"; items: TradeItem[] }
  | { type: "bar"; t: number; o: number; h: number; l: number; c: number; v: number | null; origin: string; product: string }
  | { type: "heartbeat" }
  /** Client-made: the socket (re)opened, so what was held may be stale. */
  | { type: "reconnect" };

export type LiveBook = Book & { topOnly: boolean; delayed: boolean; ts: number };
export type StreamState = {
  status: { products: ProductStatus[]; note: string | null; session: Session | null } | null;
  book: LiveBook | null;
  /** At most 50, newest first. */
  trades: TradeItem[];
  bar: Candle | null;
  /** Socket opens so far (the first included): a later one means frames were missed. */
  opens: number;
};

export const MAX_TRADES = 50;
export const emptyStream = (): StreamState => ({ status: null, book: null, trades: [], bar: null, opens: 0 });

export function parseFrame(raw: string): MarketFrame | null {
  try {
    const f = JSON.parse(raw);
    return f && typeof f.type === "string" ? (f as MarketFrame) : null;
  } catch {
    return null;
  }
}

export function reduceFrame(s: StreamState, f: MarketFrame): StreamState {
  switch (f.type) {
    case "status":
      return { ...s, status: { products: f.products, note: f.note ?? null, session: f.session ?? null } };
    case "book":
      // the server sends best first; sort anyway so the ladder never depends on it
      return {
        ...s,
        book: {
          bids: f.bids.map(([price, size]) => ({ price, size })).sort((a, b) => b.price - a.price),
          asks: f.asks.map(([price, size]) => ({ price, size })).sort((a, b) => a.price - b.price),
          topOnly: f.top_only, delayed: f.delayed, ts: f.ts,
        },
      };
    case "trades":
      // a frame is oldest first; stable sort keeps later arrivals first among equal times
      return { ...s, trades: [...[...f.items].reverse(), ...s.trades].sort((a, b) => b.t - a.t).slice(0, MAX_TRADES) };
    case "reconnect":
      // the server sends a fresh book on open and may replay trades: drop both
      return { ...s, trades: [], book: null, opens: s.opens + 1 };
    case "bar":
      return { ...s, bar: { time: f.t, open: f.o, high: f.h, low: f.l, close: f.c, volume: f.v ?? 0, origin: f.origin, product: f.product } };
    default:
      return s;
  }
}

export function marketStreamUrl(loc: { protocol: string; host: string }, apiBase: string, instrumentId: number): string {
  const scheme = loc.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${loc.host}${apiBase}/market/stream?instrument_id=${instrumentId}`;
}

/** Opens the stream for one listing and reconnects with backoff; a socket silent past the
 *  watchdog (the server heartbeats every 15 s) is closed and reopened. Returns the closer. */
export function openMarketStream(instrumentId: number, onFrame: (f: MarketFrame) => void, apiBase = ""): () => void {
  let socket: WebSocket | null = null;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let watchdog: ReturnType<typeof setTimeout> | undefined;
  let attempt = 0;
  let stopped = false;
  const arm = (s: WebSocket) => {
    clearTimeout(watchdog);
    watchdog = setTimeout(() => s.close(), WATCHDOG_MS);
  };
  const connect = () => {
    const s = new WebSocket(marketStreamUrl(window.location, apiBase, instrumentId));
    socket = s;
    s.onopen = () => { attempt = 0; arm(s); onFrame({ type: "reconnect" }); };
    s.onmessage = (e) => {
      arm(s);
      const f = typeof e.data === "string" ? parseFrame(e.data) : null;
      if (f) onFrame(f);
    };
    s.onclose = () => {
      clearTimeout(watchdog);
      if (!stopped) retry = setTimeout(connect, reconnectDelayMs(attempt++));
    };
  };
  connect();
  return () => {
    stopped = true;
    clearTimeout(retry);
    clearTimeout(watchdog);
    socket?.close();
  };
}

export type MarkQuote = { bid: number | null; ask: number | null; mid: number | null; prev_close: number | null };
export type HeaderQuote = { last: number | null; bid: number | null; ask: number | null; changePct: number | null };

/** Header numbers: the stream (last trade, else live bar, else book mid) over /marks, change vs prev close. */
export function headerQuote(marks: MarkQuote | null, s: StreamState): HeaderQuote {
  const b = s.book;
  const bid = b?.bids[0]?.price ?? marks?.bid ?? null;
  const ask = b?.asks[0]?.price ?? marks?.ask ?? null;
  const bookMid = b?.bids[0] && b.asks[0] ? (b.bids[0].price + b.asks[0].price) / 2 : null;
  const last = s.trades[0]?.p ?? s.bar?.close ?? bookMid ?? marks?.mid ?? null;
  const prev = marks?.prev_close ?? null;
  const changePct = last !== null && prev !== null && prev !== 0 ? ((last - prev) / prev) * 100 : null;
  return { last, bid, ask, changePct };
}
