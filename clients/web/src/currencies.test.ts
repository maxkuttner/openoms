import { test } from "node:test";
import assert from "node:assert/strict";
import { draftBody, draftError, draftOf, emptyDraft, unknownCurrencies } from "./currencies.ts";

test("a new draft prefills an upper-cased code", () => {
  assert.equal(emptyDraft("usd1").code, "USD1");
});

test("valid drafts pass and build the body", () => {
  const d = { code: " xrp ", name: " XRP ", numeric: "", decimals: "8" };
  assert.equal(draftError(d), null);
  assert.deepEqual(draftBody(d), { code: "XRP", name: "XRP", numeric_code: null, minor_units: 8 });
});

test("drafts are checked like the server checks them", () => {
  const ok = { code: "ZAR", name: "Rand", numeric: "710", decimals: "2" };
  assert.equal(draftError(ok), null);
  assert.match(draftError({ ...ok, code: "US-D" })!, /Code/);
  assert.match(draftError({ ...ok, code: "ABCDEFGHIJKLM" })!, /Code/);
  assert.match(draftError({ ...ok, name: " " })!, /Name/);
  assert.match(draftError({ ...ok, numeric: "71" })!, /Numeric/);
  assert.match(draftError({ ...ok, decimals: "2.5" })!, /Decimals/);
  assert.match(draftError({ ...ok, decimals: "19" })!, /Decimals/);
});

test("an existing currency round-trips through a draft", () => {
  const c = { code: "BTC", name: "Bitcoin", numeric_code: null, minor_units: 8, is_active: true };
  assert.deepEqual(draftBody(draftOf(c)), { code: "BTC", name: "Bitcoin", numeric_code: null, minor_units: 8 });
});

test("a load report's unknown currencies become add links, junk left out", () => {
  const reasons = ["unknown venue XFOO", "unknown currency AED", "unknown currency 456", "unknown currency xrp", "unknown currency AED"];
  assert.deepEqual(unknownCurrencies(reasons), ["AED", "XRP"]);
  assert.deepEqual(unknownCurrencies(undefined), []);
});
