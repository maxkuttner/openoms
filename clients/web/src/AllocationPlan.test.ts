import { test } from "node:test";
import assert from "node:assert/strict";
import { allocateOffered, allocationBody, childChoices, planProblem, planShares, refusalText, type AllocationPlanValue } from "./allocations.ts";

const plan = (mode: AllocationPlanValue["mode"], ...ws: number[]): AllocationPlanValue => ({
  mode, legs: ws.map((weight, i) => ({ portfolio_id: `p${i}`, weight })),
});
const name = (id: string) => `PF-${id}`;

test("fixed_plan_must_sum_to_quantity", () => {
  assert.equal(planProblem(plan("fixed", 4, 6), 10), null);
  assert.match(planProblem(plan("fixed", 4, 5), 10)!, /add up to 9, but must add up to 10/);
  assert.match(planProblem(plan("fixed", 4, 6), 0)!, /quantity first/);
});

test("percent_plan_must_sum_to_100", () => {
  assert.equal(planProblem(plan("percent", 30, 70), 10), null);
  assert.equal(planProblem(plan("percent", 33.333333, 33.333333, 33.333334), 10), null);
  assert.match(planProblem(plan("percent", 30, 60), 10)!, /add up to 90, but must add up to 100/);
});

test("weight_plan_needs_only_positive_numbers", () => {
  assert.equal(planProblem(plan("weight", 1, 9), 10), null);
  assert.match(planProblem(plan("weight", 1, 0), 10, name)!, /PF-p1: the amount must be above zero/);
});

test("plan_names_the_bad_leg", () => {
  const dup = plan("weight", 1, 1);
  dup.legs[1].portfolio_id = "p0";
  assert.equal(planProblem(dup, 10, name), "PF-p0 is in the plan twice.");
  const blank = plan("weight", 1, 1);
  blank.legs[1].portfolio_id = "";
  assert.match(planProblem(blank, 10)!, /Pick a portfolio/);
  assert.equal(planProblem({ mode: "weight", legs: [] }, 10), "Add at least one portfolio.");
});

test("only_one_leg_takes_the_rest", () => {
  const p = plan("weight", 1, 1);
  p.legs.forEach((l) => (l.residual = true));
  assert.match(planProblem(p, 10)!, /Only one leg/);
});

test("submit_is_disabled_for_an_invalid_plan", () => {
  // The ticket disables Review while planProblem is not null.
  assert.notEqual(planProblem(plan("percent", 50), 10), null);
  assert.equal(planShares(plan("percent", 50), 10), null);
});

test("preview_uses_the_rest_leg_and_the_server_rounding", () => {
  assert.deepEqual(planShares(plan("weight", 1, 1, 1), 10), [3.33333334, 3.33333333, 3.33333333]);
  const p = plan("weight", 1, 1, 1);
  p.legs[2].residual = true;
  const s = planShares(p, 10)!;
  assert.equal(Math.round(s.reduce((a, b) => a + b, 0) * 1e8), 10 * 1e8);
});

test("residual_flag_is_sent_only_when_marked", () => {
  const p = plan("percent", 40, 60);
  p.legs[1].residual = true;
  assert.deepEqual(allocationBody(p), {
    mode: "percent",
    legs: [{ portfolio_id: "p0", weight: 40 }, { portfolio_id: "p1", weight: 60, residual: true }],
  });
});

test("switch_hidden_without_can_allocate", () => {
  const adv = { takeProfit: "", oco: false };
  assert.equal(allocateOffered({ can_allocate: false }, "market", adv), false);
  assert.equal(allocateOffered(undefined, "market", adv), false);
  assert.equal(allocateOffered({ can_allocate: true }, "limit", adv), true);
  assert.equal(allocateOffered({ can_allocate: true }, "stop", adv), false);
  assert.equal(allocateOffered({ can_allocate: true }, "market", { takeProfit: "10", oco: false }), false);
  assert.equal(allocateOffered({ can_allocate: true }, "market", { takeProfit: "", oco: true }), false);
});

test("children_are_tradeable_active_and_not_the_block_portfolio", () => {
  const ps = [
    { portfolio_id: "a", can_trade: true, status: "ACTIVE" },
    { portfolio_id: "b", can_trade: true, status: "ACTIVE" },
    { portfolio_id: "c", can_trade: false, status: "ACTIVE" },
    { portfolio_id: "d", can_trade: true, status: "CLOSED" },
  ];
  assert.deepEqual(childChoices(ps, "a").map((p) => p.portfolio_id), ["b"]);
});

test("refusal_text_keeps_the_child_name", () => {
  const m = "child KID1: child needs approval";
  assert.match(refusalText(`child_needs_approval ${m}`), /child portfolio would need approval.*KID1/);
  assert.match(refusalText("block_needs_approval"), /never held/);
  assert.equal(refusalText("child KID2: compliance_blocked: no"), "child KID2: compliance_blocked: no");
});
