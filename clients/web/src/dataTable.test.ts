import { test } from "node:test";
import assert from "node:assert/strict";
import { clearFilters, initialTable, isActive, lastPage, rangeLabel, setFilter, toParams, toggleSort } from "./dataTable.ts";

test("a header click sorts ascending, a second flips, and both go back to page one", () => {
  let s = { ...initialTable("symbol"), page: 3 };
  s = toggleSort(s, "name");
  assert.deepEqual([s.sort, s.dir, s.page], ["name", "asc", 0]);
  s = toggleSort(s, "name");
  assert.equal(s.dir, "desc");
  s = toggleSort(s, "venue");
  assert.deepEqual([s.sort, s.dir], ["venue", "asc"]);
});

test("an empty filter counts as none and is dropped", () => {
  assert.equal(isActive({ kind: "text", value: "  " }), false);
  assert.equal(isActive({ kind: "list", values: [] }), false);
  assert.equal(isActive({ kind: "range", min: "", max: " " }), false);
  let s = setFilter(initialTable("symbol"), "venue", { kind: "list", values: ["XNYS"] });
  assert.deepEqual(Object.keys(s.filters), ["venue"]);
  s = setFilter(s, "venue", { kind: "list", values: [] });
  assert.deepEqual(s.filters, {});
  assert.deepEqual(clearFilters(setFilter(s, "name", { kind: "text", value: "a" })).filters, {});
});

test("filters, sort and page become query parameters; a percent range is scaled", () => {
  let s = initialTable("symbol");
  s = setFilter(s, "venue", { kind: "list", values: ["XNYS", "XNAS"] });
  s = setFilter(s, "name", { kind: "text", value: " apple " });
  s = setFilter(s, "dividend_yield", { kind: "range", min: "1.5", max: "x" });
  s = { ...toggleSort(s, "dividend_yield"), page: 2 };
  const p = toParams(s, { search: "AA", empty: " " }, { dividend_yield: 0.01 });
  assert.equal(p.get("search"), "AA");
  assert.equal(p.has("empty"), false);
  assert.equal(p.get("venue"), "XNYS,XNAS");
  assert.equal(p.get("name"), "apple");
  assert.equal(p.get("min_dividend_yield"), "0.015");
  assert.equal(p.has("max_dividend_yield"), false, "a value that is not a number is left out");
  assert.deepEqual([p.get("sort"), p.get("dir"), p.get("limit"), p.get("offset")], ["dividend_yield", "asc", "50", "100"]);
});

test("the range label and the last page", () => {
  const s = { ...initialTable("symbol"), page: 1 };
  assert.equal(rangeLabel(s, 50, 41237), "51–100 of 41,237");
  assert.equal(rangeLabel(s, 0, 0), "0 of 0");
  assert.equal(lastPage(s, 101), 2);
  assert.equal(lastPage(s, 0), 0);
});
