// The position row of GET /portfolios/{id}/positions. Prices are in each
// instrument's own currency; every money field is a Money with the amount in
// that currency and, in `base`, in the portfolio's base currency. Totals come
// from GET /portfolios/{id}/totals.

import type { Money } from "./money.ts";

// Mirrors src/positions.rs Position. mark, market_value, unrealized_pnl and
// mark_ts are None when the price ladder finds no price (no_price_reason says
// why) — no source set up, no quote and no recent close — and MUST stay
// nullable here. Defaulting them (in the type, or with `?? 0`) would turn an
// honest "we don't know" into a lie that reads as a real, zero-valued P&L.
export interface PositionRow {
  portfolio_id: string;
  instrument_id: string;
  instrument_symbol: string | null;
  instrument_name: string | null;
  currency: string;
  net_qty: number;
  avg_cost: number;
  realized_pnl: Money;
  updated_at: string;
  mark: number | null;
  market_value: Money | null;
  unrealized_pnl: Money | null;
  /** As-of time; for a close, the instant the session closed. */
  mark_ts: string | null;
  /** Fees in currencies that do not touch the position, one per currency. */
  other_fees: Money[];
  /** Which rung of the price ladder priced it; null without a price. */
  mark_step: "mid" | "last" | "close" | null;
  /** Product code of the source (IBKR_TWS, BINANCE, …); null without a price. */
  mark_source: string | null;
  mark_delayed: boolean;
  /** YYYY-MM-DD of the close, when mark_step is "close". */
  mark_close_date: string | null;
  /** Priced at the session's last mark after the venue closed, before its official close is stored. */
  mark_at_close: boolean;
  /** Why there is no price ("no data source set up", …); null when priced. */
  no_price_reason: string | null;
  /** Previous session's close; null when unknown or when the price is that close. */
  prev_close: number | null;
  /** today's quantity × (price − previous close) × contract size; null, never 0, when unknown. */
  day_pnl: Money | null;
}
