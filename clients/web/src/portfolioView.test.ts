import { test } from "node:test";
import assert from "node:assert/strict";
import { exposureShares, fmtAmount, fmtPrice, fmtQty, pickBook } from "./portfolioView.ts";

const books = [
  { portfolio_id: "p1", code: "MAIN", can_view: true },
  { portfolio_id: "p2", code: "MM7", can_view: true },
  { portfolio_id: "p3", code: "HIDDEN", can_view: false },
];

test("pickBook prefers the URL, then the remembered book, then the first viewable", () => {
  assert.equal(pickBook(books, "MM7", "p1"), "p2");
  assert.equal(pickBook(books, null, "p2"), "p2");
  assert.equal(pickBook(books, null, null), "p1");
  assert.equal(pickBook(books, "p2", null), "p2", "an id in the URL works too");
});
test("pickBook ignores a book the user may not view or that does not exist", () => {
  assert.equal(pickBook(books, "HIDDEN", null), "p1");
  assert.equal(pickBook(books, "GONE", "p3"), "p1");
  assert.equal(pickBook([], "MAIN", null), null);
});

const p = (instrument_id: string, currency: string, market_value: number | null) => ({ instrument_id, currency, market_value });

test("exposureShares is per currency, by absolute market value, one decimal", () => {
  const s = exposureShares([p("A", "USD", 300), p("B", "USD", -100), p("C", "EUR", 50)]);
  assert.equal(s.get("A"), 75);
  assert.equal(s.get("B"), 25);
  assert.equal(s.get("C"), 100, "currencies are never mixed");
});
test("exposureShares leaves unpriced positions unknown, not zero", () => {
  const s = exposureShares([p("A", "USD", null), p("B", "USD", 0), p("C", "USD", 3)]);
  assert.equal(s.get("A"), null);
  assert.equal(s.get("B"), 0);
  assert.equal(s.get("C"), 100);
  assert.equal(exposureShares([p("Z", "USD", 0)]).get("Z"), null, "no exposure at all: no share");
});

test("numbers are rounded for reading", () => {
  assert.equal(fmtQty(3.8299999999999272), "3.83");
  assert.equal(fmtQty(-1500), "-1,500");
  assert.equal(fmtPrice(61004.5), "61,004.50");
  assert.equal(fmtPrice(0.000012345), "0.00001235");
  assert.equal(fmtAmount(25621.894), "25,621.89");
  assert.equal(fmtAmount(-0.001), "0.00", "no negative zero");
  for (const f of [fmtQty, fmtPrice, fmtAmount]) {
    assert.equal(f(null), "—");
    assert.equal(f(undefined), "—");
    assert.equal(f(Number.NaN), "—");
  }
});
