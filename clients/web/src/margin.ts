// Margin venues (perpetuals): the account's margin, what one instrument can be
// traded for, and the reduce-only / post-only flags of the ticket.
import type { OrderType, Side, TimeInForce, VenueOption } from "./components/trading/types";

// Mirrors src/margin_api.rs.
export interface PositionMargin {
  symbol: string;
  /** Signed: negative is short. */
  quantity: number;
  entry_price: number | null;
  leverage: number;
  margin_mode: string;
  liquidation_price: number | null;
  margin_used: number;
  unrealized_pnl: number;
}

export interface AccountMargin {
  currency: string;
  account_value: number;
  margin_used: number;
  maintenance_margin: number;
  available: number;
  position_notional: number;
  positions: PositionMargin[];
}

export interface InstrumentMargin {
  symbol: string;
  leverage: number;
  margin_mode: string;
  max_buy: number;
  max_sell: number;
  mark_price: number | null;
}

export interface MarginView {
  account: AccountMargin | null;
  instrument: InstrumentMargin | null;
}

export const money = (n: number): string => n.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });

export const leverageLabel = (value: number, mode: string): string => `${value}× ${mode}`;

/** The venue account's position in the ticket's instrument, if it holds one. */
export function heldPosition(m: MarginView): PositionMargin | null {
  if (!m.account || !m.instrument) return null;
  return m.account.positions.find((p) => p.symbol === m.instrument!.symbol && p.quantity !== 0) ?? null;
}

/**
 * The largest order on the ticket's side, and whether the quantity is above it.
 * Order entry refuses an order above it, unless it is reduce-only.
 */
export function sizeCheck(m: InstrumentMargin | null, side: Side, quantity: number, reduceOnly: boolean): { max: number; over: boolean } | null {
  if (!m) return null;
  const max = side === "sell" ? m.max_sell : m.max_buy;
  return { max, over: !reduceOnly && quantity > max };
}

export type OrderFlags = { reduceOnly: boolean; postOnly: boolean };

export const NO_FLAGS: OrderFlags = { reduceOnly: false, postOnly: false };

/**
 * The flags the ticket offers: those the venue takes, for a single order.
 * Post-only also needs a resting limit order (good till canceled or day).
 */
export function flagsOffered(venue: VenueOption | null, orderType: OrderType, tif: TimeInForce, singleOrder: boolean): OrderFlags {
  const takes = (flag: string) => singleOrder && !!venue?.order_flags?.includes(flag);
  return {
    reduceOnly: takes("reduce_only"),
    postOnly: takes("post_only") && orderType === "limit" && (tif === "gtc" || tif === "day"),
  };
}

/** The chosen flags that still apply: a flag the ticket no longer offers is not sent. */
export function flagsSent(chosen: OrderFlags, offered: OrderFlags): OrderFlags {
  return { reduceOnly: chosen.reduceOnly && offered.reduceOnly, postOnly: chosen.postOnly && offered.postOnly };
}

/** What the flags do, for the confirmation. */
export function flagsConfirmText(f: OrderFlags): string {
  return [
    f.reduceOnly ? " · reduce-only: it can only shrink the position at the venue" : "",
    f.postOnly ? " · post-only: the venue cancels it if it would fill at once" : "",
  ].join("");
}
