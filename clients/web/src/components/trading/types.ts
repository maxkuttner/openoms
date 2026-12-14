export type Side = "buy" | "sell";
export type OrderType = "market" | "limit" | "stop" | "stop_limit" | "trailing_stop";
/** How an order type reaches the market on a venue. Mirrors order_entry::Placement. */
export type Placement = "native" | "synthetic" | "refused";

/** The ticket's Advanced fields. Strings, as typed. */
export interface AdvancedState {
  stopPrice: string;
  trailMode: "amount" | "percent";
  trailValue: string;
  takeProfit: string;
  stopLoss: string;
  oco: boolean;
  /** The second order of an OCO pair: same side and size, one price. */
  ocoType: "limit" | "stop";
  ocoPrice: string;
}

export const EMPTY_ADVANCED: AdvancedState = {
  stopPrice: "", trailMode: "amount", trailValue: "",
  takeProfit: "", stopLoss: "", oco: false, ocoType: "limit", ocoPrice: "",
};

export type VenueInfo = VenueOption;
export type TimeInForce = "day" | "gtc" | "ioc" | "fok";

// Mirrors src/handlers.rs's MarkRow. A field is null when that half of the
// data (live mark, or previous close) hasn't been populated for this
// instrument yet — never a fabricated 0, so callers must not `?? 0` these.
export interface MarkRow {
  instrument_id: number;
  bid: number | null;
  ask: number | null;
  mid: number | null;
  prev_close: number | null;
  pct_change: number | null;
  /** The mark and where it came from (see /marks). */
  price: number | null;
  step: "mid" | "last" | "close" | null;
  at_close: boolean;
  source: string | null;
  delayed: boolean;
  as_of: string | null;
  close_date: string | null;
  no_price_reason: string | null;
}

// Mirrors src/handlers.rs's VenueOption. `reason` is set only when
// `eligible` is false — never both null-checked independently, since they
// always agree by construction on the server.
export interface VenueOption {
  broker_code: string;
  environment: string | null;
  broker_connection_code: string | null;
  account_id: string | null;
  eligible: boolean;
  reason: string | null;
  native_order_types: string[];
  /** The groups (bracket, oco) the venue holds itself. */
  native_contingencies: string[];
  /** The order flags (reduce_only, post_only) the venue takes. */
  order_flags: string[];
}

// Mirrors src/admin.rs's InstrumentSummary (GET /instruments).
export interface SearchInstrument {
  id: number;
  symbol: string;
  name: string;
  venue: string;
  asset_class: string;
  instrument_class: string;
  status: string;
  has_options: boolean;
}

// One leg of a strategy assembled in the Options tab's Strategy mode, handed to
// StrategyTicket on "Open strategy ticket".
export interface StrategyLeg {
  instrumentId: string;
  symbol: string;
  optionKind: "CALL" | "PUT";
  strike: number;
  expiry: string; // YYYY-MM-DD
  side: Side;
  // The touched bid/ask at pick time, shown on the ticket for reference —
  // never sent to the server. submitOrder always trades at whatever
  // order type/price the ticket itself is set to.
  referencePrice: number | null;
  /** Contracts; 1 when absent (a butterfly's body is 2). */
  quantity?: number;
}
