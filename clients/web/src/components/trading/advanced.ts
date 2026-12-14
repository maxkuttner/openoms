// Pure logic of the Advanced order section: placement, checks, request body.
import type { AlgoRequest } from "../../api/types";
import type { AdvancedState, OrderType, Placement, Side, TimeInForce, VenueInfo } from "./types";

/** What the OMS sends for the second order of an OCO pair. */
export type WireOrder = {
  order_id: string;
  client_order_id: string;
  portfolio_id: string;
  account_id?: string;
  instrument_id: string;
  side: Side;
  quantity: number;
  order_type: OrderType;
  time_in_force: TimeInForce;
  limit_price?: number;
  stop_price?: number;
};

export type Contingency =
  | { kind: "bracket"; take_profit: number; stop_loss: number }
  | { kind: "oco"; other: WireOrder };

export const ORDER_TYPE_LABEL: Record<OrderType, string> = {
  market: "Market",
  limit: "Limit",
  stop: "Stop",
  stop_limit: "Stop-limit",
  trailing_stop: "Trailing stop",
};

/** Same rule as order_entry::placement: the server decides; this only shows it. */
export function placementFor(venue: VenueInfo, orderType: OrderType): Placement {
  switch (orderType) {
    case "market":
    case "limit":
      return "native";
    case "trailing_stop":
      return "synthetic";
    case "stop":
      return venue.native_order_types.includes("stop") ? "native" : "synthetic";
    case "stop_limit":
      return venue.native_order_types.includes("stop_limit") ? "native" : "refused";
  }
}

export const REFUSED_REASON = "This venue cannot hold a stop-limit order, and the OMS does not hold one itself.";

const num = (s: string) => (s.trim() === "" ? NaN : Number(s));
const pos = (s: string) => num(s) > 0;

/** The one thing wrong with the Advanced fields, or null when they can be sent. */
export type TicketContext = { side: Side; hasAccount: boolean };

/** Time in force a stop or stop-limit can take. */
export const STOP_TIFS: TimeInForce[] = ["day", "gtc"];

/** The tif that goes out: held stops are GTC, native stops take day or gtc only. */
export function effectiveTif(orderType: OrderType, tif: TimeInForce, holdsGtc: boolean): TimeInForce {
  if (holdsGtc) return "gtc";
  if ((orderType === "stop" || orderType === "stop_limit") && !STOP_TIFS.includes(tif)) return "day";
  return tif;
}

/** Price the entry is expected at, when the ticket knows one. */
function entryPrice(orderType: OrderType, a: AdvancedState, limitPrice: number | string): number {
  if (orderType === "limit" || orderType === "stop_limit") return Number(limitPrice);
  if (orderType === "stop") return num(a.stopPrice);
  return NaN;
}

export function advancedProblem(
  orderType: OrderType,
  a: AdvancedState,
  limitPrice: number | string,
  ctx: TicketContext = { side: "buy", hasAccount: true },
): string | null {
  if (orderType !== "market" && orderType !== "limit" && !ctx.hasAccount) return "Pick a venue account for this order type.";
  if ((orderType === "stop" || orderType === "stop_limit") && !pos(a.stopPrice)) return "Enter a stop price.";
  if (orderType === "stop_limit" && !(Number(limitPrice) > 0)) return "Enter a limit price.";
  if (orderType === "trailing_stop") {
    if (!pos(a.trailValue)) return "Enter a trail distance.";
    if (a.trailMode === "percent" && num(a.trailValue) >= 100) return "Trail percent must be below 100.";
  }
  const hasTp = a.takeProfit.trim() !== "";
  const hasSl = a.stopLoss.trim() !== "";
  if (hasTp !== hasSl) return "Take profit and stop loss go together.";
  if (hasTp && (!pos(a.takeProfit) || !pos(a.stopLoss))) return "Take profit and stop loss must be above 0.";
  if (hasTp && orderType === "trailing_stop") return "A trailing stop cannot be a bracket entry.";
  if (hasTp) {
    const entry = entryPrice(orderType, a, limitPrice);
    const tp = num(a.takeProfit);
    const sl = num(a.stopLoss);
    if (entry > 0) {
      const ok = ctx.side === "buy" ? sl < entry && entry < tp : tp < entry && entry < sl;
      if (!ok) {
        return ctx.side === "buy"
          ? "For a buy, stop loss must be below the entry and take profit above."
          : "For a sell, take profit must be below the entry and stop loss above.";
      }
    }
  }
  if (a.oco && hasTp) return "Use a bracket or OCO, not both.";
  if (a.oco && !pos(a.ocoPrice)) return "OCO needs a second leg: enter its price.";
  return null;
}

export type OrderFields = {
  orderType: OrderType;
  limitPrice?: number;
  stopPrice?: number;
  trailAmount?: number;
  trailPercent?: number;
};

/** Which price fields go out for the chosen type. Others are left off. */
export function orderFields(orderType: OrderType, limitPrice: number | string, a: AdvancedState): OrderFields {
  const out: OrderFields = { orderType };
  if (orderType === "limit" || orderType === "stop_limit") out.limitPrice = Number(limitPrice);
  if (orderType === "stop" || orderType === "stop_limit") out.stopPrice = Number(a.stopPrice);
  if (orderType === "trailing_stop") {
    if (a.trailMode === "amount") out.trailAmount = Number(a.trailValue);
    else out.trailPercent = Number(a.trailValue);
  }
  return out;
}

export type SubmitBodyParams = OrderFields & {
  orderId: string;
  clientOrderId: string;
  portfolioId: string;
  accountId?: string;
  instrumentId: string;
  side: Side;
  quantity: number;
  timeInForce: TimeInForce;
  contingency?: Contingency;
  /** A block order: the plan that splits the fill. */
  allocation?: { mode: string; legs: { portfolio_id: string; weight: number; residual?: boolean }[] };
  /** An execution algorithm: the OMS cuts the order into children over a window. */
  algo?: AlgoRequest;
  /** The order may only shrink the position (venues that take reduce_only). */
  reduceOnly?: boolean;
  /** The order must rest on the book (venues that take post_only). */
  postOnly?: boolean;
};

/** The POST /orders/submit body. Absent fields are undefined, so JSON drops them. */
export function submitBody(p: SubmitBodyParams) {
  return {
    order_id: p.orderId,
    client_order_id: p.clientOrderId,
    portfolio_id: p.portfolioId,
    instrument_id: p.instrumentId,
    side: p.side,
    quantity: p.quantity,
    order_type: p.orderType,
    time_in_force: p.timeInForce,
    limit_price: p.limitPrice,
    stop_price: p.stopPrice,
    trail_amount: p.trailAmount,
    trail_percent: p.trailPercent,
    account_id: p.accountId,
    contingency: p.contingency,
    allocation: p.allocation,
    algo: p.algo,
    reduce_only: p.reduceOnly || undefined,
    post_only: p.postOnly || undefined,
  };
}

/** Bracket from take profit and stop loss, or OCO with a second order, or none. */
export function contingencyFor(
  a: AdvancedState,
  entry: Omit<WireOrder, "order_id" | "client_order_id" | "order_type" | "limit_price" | "stop_price"> & { otherOrderId: string },
): Contingency | undefined {
  if (a.oco) {
    const price = Number(a.ocoPrice);
    return {
      kind: "oco",
      other: {
        order_id: entry.otherOrderId,
        client_order_id: entry.otherOrderId,
        portfolio_id: entry.portfolio_id,
        account_id: entry.account_id,
        instrument_id: entry.instrument_id,
        side: entry.side,
        quantity: entry.quantity,
        order_type: a.ocoType,
        time_in_force: entry.time_in_force,
        limit_price: a.ocoType === "limit" ? price : undefined,
        stop_price: a.ocoType === "stop" ? price : undefined,
      },
    };
  }
  if (a.takeProfit.trim() !== "" && a.stopLoss.trim() !== "") {
    return { kind: "bracket", take_profit: Number(a.takeProfit), stop_loss: Number(a.stopLoss) };
  }
  return undefined;
}
