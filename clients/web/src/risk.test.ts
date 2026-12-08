import { test } from "node:test";
import assert from "node:assert/strict";
import { flattenAllowed, killScopes, killSummary, mayResumeHalt, reportHasFailures, riskErrorText } from "./risk.ts";

test("the scopes come from the server status", () => {
  assert.deepEqual(killScopes({ kill_scopes: ["own"] }), ["own"]);
  assert.deepEqual(killScopes({ kill_scopes: ["own", "managed", "all"] }), ["own", "managed", "all"]);
});

test("viewer_gets_no_kill_button", () => {
  assert.deepEqual(killScopes({ kill_scopes: [] }), []);
  assert.deepEqual(killScopes(undefined), []);
});

test("flatten_is_off_for_own_scope", () => {
  assert.equal(flattenAllowed("own"), false);
  assert.equal(flattenAllowed("managed"), true);
  assert.equal(flattenAllowed("all"), true);
});

test("resume is hidden when the halt is wider than the caller's scopes", () => {
  assert.equal(mayResumeHalt(["own"], "admin"), false);
  assert.equal(mayResumeHalt(["own", "managed"], "admin"), false);
  assert.equal(mayResumeHalt(["own", "managed", "all"], "admin"), true);
  assert.equal(mayResumeHalt(["own"], "pm"), false);
  assert.equal(mayResumeHalt(["own", "managed"], "pm"), true);
  assert.equal(mayResumeHalt(["own"], "limit"), true);
  assert.equal(mayResumeHalt([], "limit"), false);
});

test("summary and failures", () => {
  assert.match(killSummary("managed", false), /halt your managed portfolios\. Strategy sessions stay connected\.$/);
  assert.match(killSummary("all", true), /close all positions/);
  assert.equal(reportHasFailures({ cancel_failures: [], flatten_failures: ["x"] }), true);
  assert.equal(reportHasFailures({ cancel_failures: [], flatten_failures: [] }), false);
});

test("403 reads as 2FA only for an mfa_required body", () => {
  assert.equal(riskErrorText(403, '{"error":"mfa_required"}', "resume"), "Sign in with 2FA to do this.");
  assert.equal(riskErrorText(403, "forbidden", "resume"), "You may not resume this halt.");
  assert.equal(riskErrorText(403, "forbidden", "kill"), "You may not kill this scope.");
  assert.equal(riskErrorText(400, "resume first", "resume"), "400: resume first");
});
