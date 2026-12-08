import { test } from "node:test";
import assert from "node:assert/strict";
import { flattenAllowed, killScopes, killSummary, reportHasFailures, riskErrorText } from "./risk.ts";

const pf = (o: Partial<{ can_trade: boolean; can_allocate: boolean }>) =>
  ({ portfolio_id: "p", code: "P", name: "P", status: "ACTIVE", base_currency: "USD", can_trade: false, can_view: true, can_allocate: false, ...o });

test("trader_sees_only_own_scope", () => {
  assert.deepEqual(killScopes({ role: "user", portfolios: [pf({ can_trade: true })] }), ["own"]);
});

test("pm_sees_own_and_managed", () => {
  assert.deepEqual(killScopes({ role: "user", portfolios: [pf({ can_trade: true, can_allocate: true })] }), ["own", "managed"]);
});

test("admin_sees_all_three", () => {
  assert.deepEqual(killScopes({ role: "admin", portfolios: [] }), ["own", "managed", "all"]);
});

test("flatten_is_off_for_own_scope", () => {
  assert.equal(flattenAllowed("own"), false);
  assert.equal(flattenAllowed("managed"), true);
  assert.equal(flattenAllowed("all"), true);
});

test("viewer_gets_no_kill_button", () => {
  assert.deepEqual(killScopes({ role: "user", portfolios: [pf({})] }), []);
  assert.deepEqual(killScopes(null), []);
});

test("texts: summary, 2FA hint and failures", () => {
  assert.match(killSummary("managed", false), /halt your managed portfolios\. Strategy sessions stay connected\.$/);
  assert.match(killSummary("all", true), /close all positions/);
  assert.match(riskErrorText(403, '{"error":"mfa_required"}'), /2FA/);
  assert.match(riskErrorText(403, "forbidden"), /2FA/);
  assert.equal(riskErrorText(400, "resume first"), "400: resume first");
  assert.equal(reportHasFailures({ cancel_failures: [], flatten_failures: ["x"] }), true);
  assert.equal(reportHasFailures({ cancel_failures: [], flatten_failures: [] }), false);
});
