export type UnderlyingRef = { price: number; basis: string };

type Mark = { price: number | null; step: "mid" | "last" | "close" | null; close_date: string | null };

/** "2026-12-04" -> "12-04": the month and day. */
export function shortDate(iso: string): string {
  return iso.slice(5);
}

/** The price that picks the ATM strike, and where it came from: live mid, live last, then the stored mark. */
export function underlyingRef(input: {
  bid: number | null;
  ask: number | null;
  liveLast: number | null;
  /** Close of the latest chart bar: not a trade, so it reads "bar close". */
  barClose?: number | null;
  /** The book is delayed: the mid reads "delayed mid". */
  delayed?: boolean;
  mark: Mark | null;
}): UnderlyingRef | null {
  const { bid, ask, liveLast, barClose, mark, delayed } = input;
  if (bid !== null && ask !== null && bid > 0 && ask > 0) return { price: (bid + ask) / 2, basis: delayed ? "delayed mid" : "live mid" };
  if (liveLast !== null && liveLast > 0) return { price: liveLast, basis: "live last" };
  if (barClose != null && barClose > 0) return { price: barClose, basis: "bar close" };
  if (mark && mark.price !== null && mark.price > 0) {
    if (mark.step === "close" && mark.close_date) return { price: mark.price, basis: `close ${shortDate(mark.close_date)}` };
    return { price: mark.price, basis: "last mark" };
  }
  return null;
}
