import { test } from "node:test";
import assert from "node:assert/strict";
import { NO_FLAGS, flagsConfirmText, flagsOffered, flagsSent, heldPosition, leverageLabel, sizeCheck, type MarginView } from "./margin.ts";
import type { VenueOption } from "./components/trading/types.ts";

const venue = (order_flags: string[]): VenueOption => ({
  broker_code: "HYPERLIQUID", environment: "PAPER", broker_connection_code: "hl", account_id: "a",
  eligible: true, reason: null, native_order_types: ["market", "limit"], native_contingencies: [], order_flags,
});

const view: MarginView = {
  account: {
    currency: "USDC", account_value: 1000, margin_used: 50, maintenance_margin: 10, available: 950, position_notional: 500,
    positions: [{ symbol: "ETH", quantity: -0.5, entry_price: 2000, leverage: 10, margin_mode: "cross", liquidation_price: 2400, margin_used: 50, unrealized_pnl: 0 }],
  },
  instrument: { symbol: "ETH", leverage: 10, margin_mode: "cross", max_buy: 2, max_sell: 1, mark_price: 2000 },
};

test("offers only the flags the venue takes, post-only on resting limits", () => {
  const hl = venue(["reduce_only", "post_only"]);
  assert.deepEqual(flagsOffered(hl, "limit", "gtc", true), { reduceOnly: true, postOnly: true });
  assert.deepEqual(flagsOffered(hl, "limit", "ioc", true), { reduceOnly: true, postOnly: false });
  assert.deepEqual(flagsOffered(hl, "market", "day", true), { reduceOnly: true, postOnly: false });
  assert.deepEqual(flagsOffered(venue([]), "limit", "gtc", true), NO_FLAGS);
  assert.deepEqual(flagsOffered(hl, "limit", "gtc", false), NO_FLAGS);
  assert.deepEqual(flagsOffered(null, "limit", "gtc", true), NO_FLAGS);
});

test("drops a chosen flag the ticket no longer offers", () => {
  assert.deepEqual(flagsSent({ reduceOnly: true, postOnly: true }, { reduceOnly: true, postOnly: false }), { reduceOnly: true, postOnly: false });
});

test("states what each flag does in the confirmation", () => {
  assert.equal(flagsConfirmText(NO_FLAGS), "");
  assert.equal(
    flagsConfirmText({ reduceOnly: true, postOnly: true }),
    " · reduce-only: it can only shrink the position at the venue · post-only: the venue cancels it if it would fill at once",
  );
});

test("finds the held position of the instrument", () => {
  assert.equal(heldPosition(view)?.liquidation_price, 2400);
  assert.equal(heldPosition({ ...view, instrument: { ...view.instrument!, symbol: "BTC" } }), null);
});

test("flags a quantity above the free margin on its side, unless reduce-only", () => {
  assert.deepEqual(sizeCheck(view.instrument, "buy", 2, false), { max: 2, over: false });
  assert.deepEqual(sizeCheck(view.instrument, "sell", 1.5, false), { max: 1, over: true });
  assert.deepEqual(sizeCheck(view.instrument, "sell", 1.5, true), { max: 1, over: false });
  assert.equal(sizeCheck(null, "buy", 1, false), null);
});

test("labels leverage with its mode", () => {
  assert.equal(leverageLabel(20, "isolated"), "20× isolated");
});
