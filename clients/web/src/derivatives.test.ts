import { test } from "node:test";
import assert from "node:assert/strict";
import {
  atmIndex, chainRoot, statusCopy, relayLine, tabsFor, visibleIds, isInTheMoney, quoteFromMark, chunks, chainIds, shownListing, strategyNet, shownQuote,
  type DerivativesEntry, type OptionChainRow,
} from "./derivatives.ts";

const entry = (over: Partial<DerivativesEntry> = {}): DerivativesEntry => ({
  kind: "options", venue: "OPRA", market_label: "US options (OPRA)",
  relay: { product: "IBKR_TWS", label: "IBKR" }, status: "ready", error: null,
  expiries: ["2026-12-18"], roots: ["SPY"], quotes_available: true, ...over,
});

// A chain of `n` strikes 100, 101, …; every strike has a call (id 1000+i) and a put (id 2000+i).
const chain = (n: number): OptionChainRow[] =>
  Array.from({ length: n }, (_, i) => ({
    strike: 100 + i,
    call: { instrument_id: 1000 + i, symbol: `C${i}` },
    put: { instrument_id: 2000 + i, symbol: `P${i}` },
  }));

test("tabs: chart always, options and futures only when a market lists that kind", () => {
  assert.deepEqual(tabsFor([]), ["chart"]);
  assert.deepEqual(tabsFor([entry()]), ["chart", "options"]);
  assert.deepEqual(tabsFor([entry({ kind: "futures" }), entry()]), ["chart", "options", "futures"]);
  assert.deepEqual(tabsFor([entry({ kind: "futures" })]), ["chart", "futures"]);
});

test("status copy for each status, word for word", () => {
  assert.equal(statusCopy(entry({ status: "not_listed" }), "SPY"), "No options available for SPY");
  assert.equal(statusCopy(entry({ status: "no_source", relay: null }), "SPY"), "No contract source for US options (OPRA): set up a source");
  assert.equal(statusCopy(entry({ status: "loading" }), "SPY"), "Loading contracts from US options (OPRA)…");
  assert.equal(statusCopy(entry({ status: "not_loaded" }), "SPY"), "Loading contracts from US options (OPRA)…", "the tab starts the load as it opens");
  assert.equal(statusCopy(entry({ status: "failed", error: "timeout" }), "SPY"), "Could not load contracts from US options (OPRA): timeout");
  assert.equal(statusCopy(entry({ quotes_available: false }), "SPY"), "No quotes for US options (OPRA): set up a source");
  assert.equal(statusCopy(entry(), "SPY"), null);
});

test("a ready listing without expiries reads as nothing listed", () => {
  assert.equal(statusCopy(entry({ expiries: [] }), "SPY"), "No options available for SPY");
});

test("futures listings name their own kind", () => {
  assert.equal(statusCopy(entry({ kind: "futures", status: "not_listed" }), "ES"), "No futures available for ES");
});

test("atm is the strike nearest the underlying price", () => {
  const strikes = [90, 95, 100, 105, 110];
  assert.equal(atmIndex(strikes, 101), 2);
  assert.equal(atmIndex(strikes, 103), 3);
  assert.equal(atmIndex(strikes, 1), 0);
  assert.equal(atmIndex(strikes, 500), 4);
  assert.equal(atmIndex(strikes, null), null, "no price, no ATM");
  assert.equal(atmIndex([], 100), null, "no strikes, no ATM");
});

test("visible ids: ±n strikes around the money, both sides", () => {
  const ids = visibleIds(chain(50), 25, 10);
  assert.equal(ids.length, 42);
  assert.ok(ids.includes(1015) && ids.includes(2035));
  assert.ok(!ids.includes(1014) && !ids.includes(2036));
});

test("visible window clamps at the chain ends", () => {
  assert.deepEqual(visibleIds(chain(30), 2, 10).filter((id) => id < 2000), Array.from({ length: 13 }, (_, i) => 1000 + i));
  assert.deepEqual(visibleIds(chain(30), 28, 10).filter((id) => id < 2000), Array.from({ length: 12 }, (_, i) => 1018 + i));
  assert.equal(visibleIds(chain(5), 2, 10).length, 10);
});

test("visible window: without a price it centres on the middle; missing sides are skipped", () => {
  const rows = chain(41);
  rows[20] = { ...rows[20], put: null };
  const ids = visibleIds(rows, null, 10);
  assert.equal(ids.length, 41);
  assert.ok(ids.includes(1010) && ids.includes(1030) && !ids.includes(1009));
  assert.deepEqual(visibleIds([], null, 10), []);
});

test("relay line reads market first, relay second", () => {
  assert.equal(relayLine(entry(), false), "US options (OPRA) — via IBKR");
  assert.equal(relayLine(entry(), true), "US options (OPRA) — via IBKR · Delayed");
  assert.equal(relayLine(entry({ market_label: "Deribit", relay: { product: "DERIBIT", label: "Deribit" } }), false), "Deribit — direct");
  assert.equal(relayLine(entry({ market_label: "Deribit", relay: { product: "DERIBIT", label: "Deribit" } }), true), "Deribit — direct · Delayed");
  assert.equal(relayLine(entry({ relay: null }), false), "US options (OPRA)");
});

test("the chain's root is read from its OCC symbols", () => {
  assert.equal(chainRoot([{ strike: 6000, call: { instrument_id: 1, symbol: "SPXW261218C06000000" }, put: null }]), "SPXW");
  assert.equal(chainRoot([{ strike: 6000, call: null, put: { instrument_id: 2, symbol: "SPX261218P06000000" } }]), "SPX");
  assert.equal(chainRoot([]), null);
  assert.equal(chainRoot([{ strike: 1, call: { instrument_id: 3, symbol: "BTC-27DEC26-1-C" }, put: null }]), null);
});

test("in the money: calls below the price, puts above it", () => {
  assert.equal(isInTheMoney("call", 95, 100), true);
  assert.equal(isInTheMoney("call", 105, 100), false);
  assert.equal(isInTheMoney("put", 105, 100), true);
  assert.equal(isInTheMoney("put", 95, 100), false);
  assert.equal(isInTheMoney("call", 95, null), false);
});

test("a mark stands in for strikes without live quotes: bid, ask, and a last or close as last", () => {
  const mark = { bid: 1, ask: 1.2, price: 1.1, step: "mid" as const };
  assert.deepEqual(quoteFromMark(mark), { bid: 1, ask: 1.2, last: null }, "a mid is no trade");
  assert.deepEqual(quoteFromMark({ ...mark, step: "last" }), { bid: 1, ask: 1.2, last: 1.1 });
  assert.deepEqual(quoteFromMark({ bid: null, ask: null, price: 0.9, step: "close" }), { bid: null, ask: null, last: 0.9 });
  assert.deepEqual(quoteFromMark({ bid: null, ask: null, price: null, step: null }), { bid: null, ask: null, last: null });
});

test("every contract id of a chain, in chunks small enough for one /marks URL", () => {
  assert.deepEqual(chainIds(chain(2)), [1000, 2000, 1001, 2001]);
  assert.deepEqual(chunks([1, 2, 3, 4, 5], 2), [[1, 2], [3, 4], [5]]);
  assert.deepEqual(chunks([], 2), []);
});

test("a refused load request reads as a failed listing, not as loading forever", () => {
  const e = shownListing(entry({ status: "not_loaded" }), { error: "No contract source for US options (OPRA): set up a source", answered: true });
  assert.equal(e.status, "failed");
  assert.equal(statusCopy(e, "SPY"), "Could not load contracts from US options (OPRA): No contract source for US options (OPRA): set up a source");
  const same = entry({ status: "loading" });
  assert.equal(shownListing(same, { error: null, answered: true }), same, "no error, the server's answer stands");
});

test("a load that was accepted but left the listing not loaded reads as failed, with Retry", () => {
  // Before the request is answered, not_loaded is just "starting".
  const before = entry({ status: "not_loaded" });
  assert.equal(shownListing(before, { error: null, answered: false }), before);
  // Answered, yet the listing still (or again) reads not_loaded: the load stored nothing.
  const stuck = shownListing(before, { error: null, answered: true });
  assert.equal(stuck.status, "failed");
  assert.match(statusCopy(stuck, "SPY") ?? "", /^Could not load contracts from US options \(OPRA\): /);
  // Any other answer stands.
  for (const status of ["loading", "ready", "not_listed", "no_source", "failed"] as const) {
    const e = entry({ status });
    assert.equal(shownListing(e, { error: null, answered: true }), e, status);
  }
});

test("a strategy's net is a debit or credit only when every leg has a price", () => {
  const leg = (side: "buy" | "sell", referencePrice: number | null) => ({ side, referencePrice });
  assert.equal(strategyNet([leg("buy", 2.5), leg("sell", 1)]), 1.5, "debit");
  assert.equal(strategyNet([leg("buy", 1), leg("sell", 2.5)]), -1.5, "credit");
  assert.equal(strategyNet([leg("buy", 2.5), leg("sell", null)]), null, "a leg without a price: no net");
  assert.equal(strategyNet([]), null);
});

test("a live quote wins over the last mark; only a live one is tradeable", () => {
  const mark = { bid: 1, ask: 1.2, price: 1.1, step: "mid" as const };
  assert.deepEqual(shownQuote({ bid: 2, ask: 2.2, last: null, delayed: true }, mark), { bid: 2, ask: 2.2, last: null, live: true });
  assert.deepEqual(shownQuote(undefined, mark), { bid: 1, ask: 1.2, last: null, live: false });
  assert.equal(shownQuote(undefined, undefined), undefined);
});
