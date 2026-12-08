import { test } from "node:test";
import assert from "node:assert/strict";
import {
  complianceError, portfolioBody, portfolioChanged, portfolioForm, restrictedBody, restrictedChanged, restrictionSummary,
  instrumentLabel, isStale, ruleLabel, unknownRules, toggleRule, validateApproval, validateRestriction, type PortfolioCompliance, type RestrictedInstrument,
} from "./compliance.ts";

const r = (o: Partial<RestrictedInstrument> = {}): RestrictedInstrument => ({ instrument_id: 7, mode: "BLOCK", group_ids: [], reason: null, ...o });
const p = (o: Partial<PortfolioCompliance> = {}): PortfolioCompliance => ({ portfolio_id: "p", base_currency: "USD", rules: [], approval: null, ...o });

test("a_blocked_instrument_needs_no_groups", () => assert.equal(validateRestriction(r()), null));
test("allow_groups_needs_at_least_one_group", () => {
  assert.ok(validateRestriction(r({ mode: "ALLOW_GROUPS" })));
  assert.equal(validateRestriction(r({ mode: "ALLOW_GROUPS", group_ids: ["g"] })), null);
});
test("threshold_must_be_positive", () => {
  assert.ok(validateApproval({ threshold_notional: 0, expires_after_minutes: 60 }));
  assert.ok(validateApproval({ threshold_notional: NaN, expires_after_minutes: 60 }));
  assert.equal(validateApproval({ threshold_notional: 1, expires_after_minutes: 60 }), null);
});
test("expiry_must_be_a_whole_number_of_minutes", () => {
  for (const m of [0, 1.5, 10081, NaN]) assert.ok(validateApproval({ threshold_notional: 1, expires_after_minutes: m }), String(m));
  assert.equal(validateApproval({ threshold_notional: 1, expires_after_minutes: 10080 }), null);
});
test("rule_labels_are_plain", () => {
  assert.equal(ruleLabel({ kind: "NO_INSTRUMENT_CLASS", value: "OPTION" }), "No options");
  assert.equal(ruleLabel({ kind: "NO_ASSET_CLASS", value: "CRYPTO" }), "No CRYPTO");
  assert.equal(ruleLabel({ kind: "LONG_ONLY" }), "Long only");
});
test("summary names the groups", () => {
  const groups = [{ id: "g", name: "Desk" }];
  assert.equal(restrictionSummary(r(), groups), "Blocked for everyone");
  assert.equal(restrictionSummary(r({ mode: "ALLOW_GROUPS", group_ids: ["g"] }), groups), "Only Desk");
});

test("restricted body drops groups for BLOCK and turns a blank reason into null", () => {
  assert.deepEqual(restrictedBody(r({ group_ids: ["g"], reason: "  " })), { mode: "BLOCK", group_ids: [], reason: null });
  assert.deepEqual(restrictedBody(r({ mode: "ALLOW_GROUPS", group_ids: ["g", "g"], reason: " sanctions " })), { mode: "ALLOW_GROUPS", group_ids: ["g"], reason: "sanctions" });
});
test("restricted edit: unchanged sends nothing, clearing the reason is a change", () => {
  assert.equal(restrictedChanged(r({ reason: "x" }), r({ reason: "x" })), false);
  assert.equal(restrictedChanged(r({ mode: "ALLOW_GROUPS", group_ids: ["a", "b"] }), r({ mode: "ALLOW_GROUPS", group_ids: ["b", "a"] })), false);
  assert.equal(restrictedChanged(r({ reason: "x" }), r({ reason: "" })), true);
  assert.deepEqual(restrictedBody(r({ reason: "" })).reason, null);
});

test("portfolio body sends the whole set; LONG_ONLY has no value", () => {
  const f = { ...portfolioForm(p()), rules: [{ kind: "LONG_ONLY" }, { kind: "NO_ASSET_CLASS", value: "CRYPTO" }] };
  assert.deepEqual(portfolioBody(f), { rules: [{ kind: "LONG_ONLY" }, { kind: "NO_ASSET_CLASS", value: "CRYPTO" }], approval: null });
});
test("portfolio body sets and clears the approval", () => {
  const on = { ...portfolioForm(p()), approval_on: true, threshold_notional: 5000, expires_after_minutes: 30 };
  assert.deepEqual(portfolioBody(on).approval, { threshold_notional: 5000, expires_after_minutes: 30 });
  const before = p({ approval: { threshold_notional: 5000, expires_after_minutes: 30 } });
  assert.equal(portfolioBody({ ...portfolioForm(before), approval_on: false }).approval, null);
});
test("portfolio edit: unchanged sends nothing", () => {
  const before = p({ rules: [{ kind: "LONG_ONLY" }], approval: { threshold_notional: 5, expires_after_minutes: 60 } });
  assert.equal(portfolioChanged(before, portfolioForm(before)), false);
  assert.equal(portfolioChanged(p(), portfolioForm(p())), false);
});
test("portfolio edit: each kind of change is seen", () => {
  const before = p({ rules: [{ kind: "LONG_ONLY" }], approval: { threshold_notional: 5, expires_after_minutes: 60 } });
  const f = portfolioForm(before);
  assert.equal(portfolioChanged(before, { ...f, rules: toggleRule(f.rules, { kind: "LONG_ONLY" }, false) }), true);
  assert.equal(portfolioChanged(before, { ...f, threshold_notional: 6 }), true);
  assert.equal(portfolioChanged(before, { ...f, expires_after_minutes: 61 }), true);
  assert.equal(portfolioChanged(before, { ...f, approval_on: false }), true);
});
test("toggling a rule never duplicates it", () => {
  const rule = { kind: "NO_INSTRUMENT_CLASS", value: "OPTION" };
  assert.equal(toggleRule(toggleRule([], rule, true), rule, true).length, 1);
  assert.equal(toggleRule([rule], rule, false).length, 0);
});
test("a 422 about the base currency says what to do", () => {
  assert.match(complianceError(422, "the portfolio needs a base currency while it has an approval threshold"), /Set a base currency/);
  assert.equal(complianceError(400, "bad"), "bad");
  assert.equal(complianceError(500, "x"), "500: x");
});
test("an instrument shows its symbol and name, else its id", () => {
  assert.equal(instrumentLabel({ instrument_id: 7, symbol: "AAPL", name: "Apple" }), "AAPL · Apple");
  assert.equal(instrumentLabel({ instrument_id: 7 }), "Instrument 7");
});
test("a save is stale when the server settings moved since the form loaded", () => {
  const loaded = p({ rules: [{ kind: "LONG_ONLY" }] });
  assert.equal(isStale(loaded, p({ rules: [{ kind: "LONG_ONLY" }] })), false);
  assert.equal(isStale(loaded, p({ rules: [] })), true);
  assert.equal(isStale(loaded, p({ rules: [{ kind: "LONG_ONLY" }], approval: { threshold_notional: 1, expires_after_minutes: 5 } })), true);
});
test("unrecognised rules are listed so they can be removed", () => {
  const odd = { kind: "NO_FOO", value: "X" };
  assert.deepEqual(unknownRules([{ kind: "LONG_ONLY" }, { kind: "NO_ASSET_CLASS", value: "CRYPTO" }, odd]), [odd]);
  assert.deepEqual(unknownRules([{ kind: "NO_ASSET_CLASS", value: "MARS" }]).length, 1);
  assert.equal(portfolioBody({ ...portfolioForm(p({ rules: [odd] })), rules: toggleRule([odd], odd, false) }).rules.length, 0);
});
