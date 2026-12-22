import { test } from "node:test";
import assert from "node:assert/strict";
import { applyList, compareCells, countLabel, facetValues, matchesFilter, nestRows, pageRows, readPrefs, writePrefs, type ListColumnSpec } from "./listView.ts";

type Row = { code: string; status: string; breaks: number | null };
const rows: Row[] = [
  { code: "s10", status: "Active", breaks: 2 },
  { code: "s2", status: "Archived", breaks: null },
  { code: "s1", status: "Active", breaks: 0 },
];
const cols: ListColumnSpec<Row>[] = [
  { id: "code", label: "Code", value: (r) => r.code, filter: "text" },
  { id: "status", label: "Status", value: (r) => r.status, filter: "list" },
  { id: "breaks", label: "Open breaks", value: (r) => r.breaks, filter: "range", align: "right" },
];
const base = { sort: "code", dir: "asc" as const, filters: {} };

test("sorts text naturally and numbers by value, empty cells last both ways", () => {
  assert.deepEqual(applyList(rows, cols, base).map((r) => r.code), ["s1", "s2", "s10"]);
  assert.deepEqual(applyList(rows, cols, { ...base, sort: "breaks" }).map((r) => r.code), ["s1", "s10", "s2"]);
  assert.deepEqual(applyList(rows, cols, { ...base, sort: "breaks", dir: "desc" }).map((r) => r.code), ["s10", "s1", "s2"]);
});

test("search and filters combine", () => {
  const active = { ...base, filters: { status: { kind: "list" as const, values: ["Active"] } } };
  assert.deepEqual(applyList(rows, cols, active).map((r) => r.code), ["s1", "s10"]);
  assert.deepEqual(applyList(rows, cols, active, "10", (r) => r.code).map((r) => r.code), ["s10"]);
  const range = { ...base, filters: { breaks: { kind: "range" as const, min: "1", max: "" } } };
  assert.deepEqual(applyList(rows, cols, range).map((r) => r.code), ["s10"]);
});

test("a filter on a column the list doesn't have is ignored", () => {
  const stale = { ...base, filters: { gone: { kind: "text" as const, value: "x" } } };
  assert.equal(applyList(rows, cols, stale).length, 3);
});

test("matchesFilter: empty filters pass, range skips empty cells", () => {
  assert.ok(matchesFilter("abc", { kind: "text", value: "  " }));
  assert.ok(matchesFilter("ABC", { kind: "text", value: "bc" }));
  assert.ok(!matchesFilter(null, { kind: "range", min: "0", max: "" }));
  assert.ok(matchesFilter("5", { kind: "range", min: "", max: "5" }));
});

test("compareCells keeps empty last whatever the direction", () => {
  assert.ok(compareCells(null, 1, "asc") > 0);
  assert.ok(compareCells(null, 1, "desc") > 0);
  assert.equal(compareCells("", undefined), 0);
});

test("facets, pages and the count", () => {
  assert.deepEqual(facetValues(rows, cols[1]), ["Active", "Archived"]);
  assert.deepEqual(pageRows([1, 2, 3, 4, 5], { page: 1, pageSize: 2 }), [3, 4]);
  assert.equal(countLabel(3, 3, { one: "strategy", many: "strategies" }), "3 strategies");
  assert.equal(countLabel(1, 1, { one: "strategy", many: "strategies" }), "1 strategy");
  assert.equal(countLabel(2, 1200, { one: "x", many: "xs" }), "2 of 1,200");
});

test("prefs round-trip and survive junk", () => {
  const mem = new Map<string, string>();
  const store = { getItem: (k: string) => mem.get(k) ?? null, setItem: (k: string, v: string) => void mem.set(k, v) };
  writePrefs("t", { hidden: ["a"], sort: "code", dir: "desc" }, store);
  assert.deepEqual(readPrefs("t", store), { hidden: ["a"], sort: "code", dir: "desc" });
  mem.set("oms-list:t", "{not json");
  assert.deepEqual(readPrefs("t", store), {});
  mem.set("oms-list:t", JSON.stringify({ hidden: [1, "b"], dir: "up" }));
  assert.deepEqual(readPrefs("t", store), { hidden: ["b"], sort: undefined, dir: undefined });
});

test("children nest under a listed parent, open parents only", () => {
  type O = { id: string; parent: string | null };
  const all: O[] = [{ id: "p", parent: null }, { id: "c1", parent: "p" }, { id: "c2", parent: "p" }, { id: "x", parent: "gone" }];
  const key = (o: O) => o.id;
  const par = (o: O) => o.parent;
  assert.deepEqual(nestRows(all, all, key, par, new Set()).map((d) => [d.row.id, d.kids]), [["p", 2], ["x", 0]]);
  assert.deepEqual(nestRows(all, all, key, par, new Set(["p"])).map((d) => d.row.id), ["p", "c1", "c2", "x"]);
  // A filter that keeps the parent only still shows its children when open.
  assert.deepEqual(nestRows([all[0]], all, key, par, new Set(["p"])).map((d) => d.row.id), ["p", "c1", "c2"]);
});
