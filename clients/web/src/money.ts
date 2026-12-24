// Money as the API sends it (src/money.rs): an amount in its own currency and,
// when the portfolio has a base currency and a rate into it, the same amount in
// the base currency. The page shows the base amount; the original and the rate
// are in the tooltip. Kept free of React so `npm test` can load it under node.

export interface BaseAmount {
  amount: number;
  currency: string;
  /** Units of the base currency per unit of the original currency. */
  rate: number;
  /** When the rate was priced; null for the base currency itself (rate 1). */
  rate_as_of: string | null;
  /** Where the rate came from ("EURUSD · IBKR_TWS · mid"); null for the base currency itself. */
  rate_source: string | null;
}

export interface Money {
  amount: number;
  currency: string;
  /** Null without a base currency, or without a rate into it. */
  base: BaseAmount | null;
}

const amountFormat = new Intl.NumberFormat("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const rateFormat = new Intl.NumberFormat("en-US", { maximumSignificantDigits: 6 });

/** How one money cell reads. */
export interface MoneyView {
  /** The figure in the cell; null shows a dash. */
  value: number | null;
  /** The cell text: "1,234.50", "1,234.50 EUR" without a base, or "—". */
  text: string;
  /** The original amount and the rate, when the figure is converted. */
  tip: string | null;
  /** Why there is no figure even though there is an amount (no rate). */
  warn: string | null;
}

/**
 * The cell for a money field. With a base currency it shows the base amount
 * (the header names the currency); without one it shows the amount and its own
 * currency. An amount with no rate into the base shows a dash and a warning,
 * never the unconverted figure under a base-currency header.
 */
export function moneyView(m: Money | null, baseCurrency: string | null): MoneyView {
  if (m === null) return { value: null, text: "—", tip: null, warn: null };
  if (baseCurrency === null) return { value: m.amount, text: `${amountFormat.format(m.amount)} ${m.currency}`, tip: null, warn: null };
  if (m.base === null) {
    const warn = m.amount === 0 ? null
      : `No ${m.currency}→${baseCurrency} rate: no ${m.currency}${baseCurrency} price. ${amountFormat.format(m.amount)} ${m.currency} is left out of the total.`;
    return { value: null, text: "—", tip: null, warn };
  }
  const converted = m.currency !== m.base.currency;
  const tip = converted ? `${amountFormat.format(m.amount)} ${m.currency} at ${rateText(m.base)}` : null;
  return { value: m.base.amount, text: amountFormat.format(m.base.amount), tip, warn: null };
}

/** "1.0412 (EURUSD · IBKR_TWS · mid, 14:02:11)". */
function rateText(b: BaseAmount): string {
  const parts = [b.rate_source, b.rate_as_of && new Date(b.rate_as_of).toLocaleTimeString("en-GB")].filter(Boolean);
  return parts.length ? `${rateFormat.format(b.rate)} (${parts.join(", ")})` : rateFormat.format(b.rate);
}

/** The value a money column sorts and filters by: what the cell shows. */
export const moneyValue = (m: Money | null, baseCurrency: string | null): number | null => moneyView(m, baseCurrency).value;

