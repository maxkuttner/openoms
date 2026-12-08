// Run with `npm test` (node --test; Node strips the types itself).
import { test } from "node:test";
import assert from "node:assert/strict";
import { changedOnly, initialFormValues } from "./crud.ts";

const fields = [
  { name: "code" },
  { name: "status", default: "ACTIVE" },
  { name: "enabled", type: "checkbox" as const },
];

test("a new row starts from each field's default", () => {
  assert.deepEqual(initialFormValues(fields, null), { code: "", status: "ACTIVE", enabled: false });
});

test("editing starts from the row, not the default", () => {
  assert.deepEqual(initialFormValues(fields, { code: "a", status: "CLOSED", enabled: true }), {
    code: "a",
    status: "CLOSED",
    enabled: true,
  });
});

test("changedOnly: null clears a number, unchanged and emptied selects are skipped", () => {
  const f = [{ name: "max_daily_loss", type: "number" }, { name: "max_open_orders", type: "number" }, { name: "trading_state", type: "select" }, { name: "breach_action", type: "select" }];
  const row = { max_daily_loss: 100, max_open_orders: 5, trading_state: "ACTIVE", breach_action: "REDUCING" };
  const vals = { max_daily_loss: "", max_open_orders: 5, trading_state: "ACTIVE", breach_action: "" };
  assert.deepEqual(changedOnly(vals, f, row), { max_daily_loss: null });
  assert.deepEqual(changedOnly({ ...vals, max_daily_loss: 100, trading_state: "REDUCING" }, f, row), { trading_state: "REDUCING" });
  assert.deepEqual(changedOnly({ ...row }, f, row), {});
});
