// The live-updates protocol, kept free of React and of the API client so
// `node --test` can load it on its own.
//
// The OMS sends notices, not data (src/live_updates.rs): a notice says which
// cached queries are now stale, and they refetch through the same REST calls
// as before — so what a trader may see is still decided by those endpoints.

export type UiNotice =
  | { type: "orders" }
  | { type: "positions" }
  | { type: "alerts" }
  | { type: "resync" }
  | { type: "heartbeat" }
  | { type: "marks"; instrument_ids: number[] };

// The server sends a heartbeat every 15s (src/live_updates.rs HEARTBEAT_SECS).
// Silence longer than this means the connection is dead without having said
// so — close it and reconnect rather than keep showing "Live updates".
export const WATCHDOG_MS = 40_000;

// Query keys as the trade screens build them today:
//   ["/orders", …]                    blotter list and the followed order
//   ["/portfolios", id, "positions"]  positions
//   ["/portfolios", id, "totals"]     portfolio totals (follow positions and marks)
//   ["/marks", ids[]]                 watchlist and positions marks (ids as strings)
//   ["/futures/roll-targets", id]     what each held future rolls into (follows positions)
const isOrders = (key: readonly unknown[]) => key[0] === "/orders";
const isAlerts = (key: readonly unknown[]) => key[0] === "/alerts";
const isPositions = (key: readonly unknown[]) =>
  key[0] === "/portfolios" && (key[2] === "positions" || key[2] === "totals");
const isRollTargets = (key: readonly unknown[]) => key[0] === "/futures/roll-targets";

export function staleFor(n: UiNotice): (queryKey: readonly unknown[]) => boolean {
  switch (n.type) {
    case "orders":
      return isOrders;
    case "positions":
      return (key) => isPositions(key) || isRollTargets(key);
    case "alerts":
      return isAlerts;
    case "resync":
      return () => true;
    case "heartbeat":
      return () => false;
    case "marks": {
      const moved = new Set(n.instrument_ids.map(String));
      // Positions too: the server prices unrealized P&L from these marks.
      return (key) =>
        isPositions(key) ||
        (key[0] === "/marks" && Array.isArray(key[1]) && key[1].some((id) => moved.has(String(id))));
    }
    // a notice type from a newer server: nothing this client knows to refresh
    default:
      return () => false;
  }
}

// How often positions and totals refetch. Live updates cover moves and fills,
// but the price ladder also moves with the clock (a feed going quiet, the venue
// closing, a stored close arriving) and none of that sends a notice.
export function positionsRefetchMs(live: boolean): number {
  return live ? 30_000 : 5000;
}

export function reconnectDelayMs(attempt: number): number {
  return Math.min(1000 * 2 ** attempt, 30_000);
}

export function updatesUrl(loc: { protocol: string; host: string }, apiBase: string): string {
  const scheme = loc.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${loc.host}${apiBase}/updates`;
}
