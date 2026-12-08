import { test } from "node:test";
import assert from "node:assert/strict";
import { approvePath, canApprove, expiresIn, isOpen, outcomeText, rejectBody, rejectPath, type PendingOrder } from "./approvals.ts";

const row = (over: Partial<PendingOrder> = {}): PendingOrder => ({
  order_id: "o1", portfolio_id: "p1", instrument_id: "1", instrument_symbol: "BTCUSDT", side: "buy", quantity: 10, notional: 1000,
  reason: "above threshold", submitted_by: "alice", submitted_by_id: "u-alice", requested_at: "2026-12-08T10:00:00Z", expires_at: "2026-12-09T10:00:00Z", ...over,
});

test("submitter_cannot_approve_in_the_ui", () => assert.equal(canApprove(row(), { principal_id: "u-alice" }), false));
test("others_can_approve", () => assert.equal(canApprove(row(), { principal_id: "u-bob" }), true));

test("expiry_text_counts_down", () => {
  const at = (iso: string) => expiresIn(row({ expires_at: iso }), new Date("2026-12-08T10:00:00Z"));
  assert.equal(at("2026-12-08T10:00:30Z"), "under 1 min");
  assert.equal(at("2026-12-08T10:45:00Z"), "45 min");
  assert.equal(at("2026-12-08T13:15:00Z"), "3 h 15 min");
  assert.equal(at("2026-12-10T12:00:00Z"), "2 d 2 h");
  assert.equal(at("2026-12-08T09:59:00Z"), "expired");
  assert.equal(expiresIn(row({ expires_at: null }), new Date()), "no expiry");
});

test("pending_approval_is_an_open_status", () => {
  assert.equal(isOpen("pending_approval"), true);
  assert.equal(isOpen("routed"), true);
  assert.equal(isOpen("canceled"), false);
  assert.equal(isOpen("filled"), false);
});

test("reject needs a reason and trims it", () => {
  assert.equal(rejectBody("   "), null);
  assert.deepEqual(rejectBody("  too big "), { reason: "too big" });
});

test("paths", () => {
  assert.equal(approvePath("abc"), "/approvals/abc/approve");
  assert.equal(rejectPath("abc"), "/approvals/abc/reject");
});

test("outcome text", () => {
  assert.equal(outcomeText({ outcome: "not_pending" }), "No longer waiting");
  assert.match(outcomeText({ outcome: "routed", detail: "x" }), /sent to the venue/);
  assert.match(outcomeText({ outcome: "blocked", detail: { rule_id: "r", reason: "restricted" } }), /restricted/);
  assert.match(outcomeText({ outcome: "unsettled", detail: "x" }), /Recon/);
  assert.match(outcomeText({ outcome: "algo_started", detail: "x" }), /child orders/);
});
