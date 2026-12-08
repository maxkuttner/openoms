import { test } from "node:test";
import assert from "node:assert/strict";
import { connectedText, createBody, dropCopyPath, EMPTY_FORM, formFrom, formProblem, parseAddresses, portfoliosText, updateBody } from "./dropCopy.ts";
import type { DropCopyRow } from "./api/types.ts";

const row: DropCopyRow = {
  code: "rep", sender_comp_id: "OMS", target_comp_id: "CLIENT", allowed_addresses: ["10.0.0.1"], portfolio_ids: null, enabled: true, connected: false, queued: 3,
};

test("parseAddresses splits on commas and white space and drops repeats", () => {
  assert.deepEqual(parseAddresses("10.0.0.1, 10.0.0.2\n10.0.0.1  \n"), ["10.0.0.1", "10.0.0.2"]);
  assert.deepEqual(parseAddresses(""), []);
});
test("createBody omits portfolio_ids for every portfolio", () => {
  const f = { ...EMPTY_FORM, code: " rep ", senderCompId: "OMS", targetCompId: "C", addresses: "1.1.1.1" };
  assert.deepEqual(createBody(f), { code: "rep", sender_comp_id: "OMS", target_comp_id: "C", allowed_addresses: ["1.1.1.1"] });
  assert.deepEqual(createBody({ ...f, portfolioIds: ["p1"] }).portfolio_ids, ["p1"]);
});
test("updateBody sends null for every portfolio, never an empty list", () => {
  assert.equal(updateBody({ ...formFrom(row) }).portfolio_ids, null);
  assert.deepEqual(updateBody({ ...formFrom(row), portfolioIds: ["p1"], enabled: false }), { allowed_addresses: ["10.0.0.1"], enabled: false, portfolio_ids: ["p1"] });
});
test("formProblem asks for the create fields", () => {
  assert.ok(formProblem(EMPTY_FORM, true));
  assert.equal(formProblem({ ...EMPTY_FORM, code: "a", senderCompId: "b", targetCompId: "c" }, true), null);
  assert.equal(formProblem(EMPTY_FORM, false), null);
});
test("texts", () => {
  assert.equal(portfoliosText(row, (id) => id), "All portfolios");
  assert.equal(portfoliosText({ ...row, portfolio_ids: ["a", "b"] }, (id) => id.toUpperCase()), "A, B");
  assert.equal(connectedText(row), "Not connected");
  assert.equal(connectedText({ ...row, connected: true }), "Connected");
  assert.equal(connectedText({ ...row, enabled: false, connected: true }), "Disabled");
  assert.equal(dropCopyPath("a/b"), "/admin/drop-copy/a%2Fb");
});
