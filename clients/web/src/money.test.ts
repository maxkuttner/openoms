import { test } from "node:test";
import assert from "node:assert/strict";
import { moneyView, type Money } from "./money.ts";

const eur = (amount: number, base: Money["base"]): Money => ({ amount, currency: "EUR", base });
const rate = { amount: 1041.2, currency: "USD", rate: 1.0412, rate_as_of: null, rate_source: "EURUSD · TEST · mid" };

test("without a base currency a cell shows the amount and its own currency", () => {
  assert.deepEqual(moneyView(eur(1000, null), null), { value: 1000, text: "1,000.00 EUR", tip: null, warn: null });
});

test("with a base currency a cell shows the base amount; the original and the rate are in the tooltip", () => {
  const v = moneyView(eur(1000, rate), "USD");
  assert.equal(v.value, 1041.2);
  assert.equal(v.text, "1,041.20");
  assert.equal(v.tip, "1,000.00 EUR at 1.0412 (EURUSD · TEST · mid)");
  assert.equal(v.warn, null);
});

test("an amount already in the base currency has no tooltip", () => {
  const usd: Money = { amount: 5, currency: "USD", base: { amount: 5, currency: "USD", rate: 1, rate_as_of: null, rate_source: null } };
  assert.equal(moneyView(usd, "USD").tip, null);
});

test("no rate: a dash and a warning, never the unconverted figure", () => {
  const v = moneyView(eur(385, null), "USD");
  assert.equal(v.value, null);
  assert.equal(v.text, "—");
  assert.match(v.warn!, /No EUR→USD rate: no EURUSD price\. 385\.00 EUR is left out of the total\./);
  assert.equal(moneyView(eur(0, null), "USD").warn, null, "nothing to leave out");
});

test("no value: a dash", () => {
  assert.deepEqual(moneyView(null, "USD"), { value: null, text: "—", tip: null, warn: null });
});
