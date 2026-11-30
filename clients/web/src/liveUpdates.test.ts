// Run with `npm test` (node --test; Node strips the types itself).
import { test } from "node:test";
import assert from "node:assert/strict";
import { positionsRefetchMs, reconnectDelayMs, staleFor, updatesUrl, WATCHDOG_MS, type UiNotice } from "./api/liveUpdatesCore.ts";

const blotter = ["/orders", { portfolioId: "p", limit: 200 }];
const followed = ["/orders", "o-1", "state"];
const positions = ["/portfolios", "p", "positions"];
const totals = ["/portfolios", "p", "totals"];
const marks = (ids: string[]) => ["/marks", ids];

test("orders notice stales blotter queries only", () => {
  const stale = staleFor({ type: "orders" });
  assert.equal(stale(blotter), true);
  assert.equal(stale(followed), true);
  assert.equal(stale(positions), false);
  assert.equal(stale(marks(["1"])), false);
});

test("positions notice stales positions queries only", () => {
  const stale = staleFor({ type: "positions" });
  assert.equal(stale(positions), true);
  assert.equal(stale(blotter), false);
  assert.equal(stale(marks(["1"])), false);
});

test("positions and marks notices stale portfolio totals too", () => {
  assert.equal(staleFor({ type: "positions" })(totals), true);
  assert.equal(staleFor({ type: "marks", instrument_ids: [3] })(totals), true);
  assert.equal(staleFor({ type: "orders" })(totals), false);
});

test("marks notice stales intersecting marks and all positions", () => {
  const stale = staleFor({ type: "marks", instrument_ids: [3] });
  assert.equal(stale(marks(["3", "4"])), true);
  assert.equal(stale(positions), true);
  assert.equal(stale(marks(["5"])), false);
  assert.equal(stale(blotter), false);
});

test("resync stales everything", () => {
  const stale = staleFor({ type: "resync" });
  for (const key of [blotter, followed, positions, marks(["9"]), ["/auth/me"]]) assert.equal(stale(key), true);
});

test("reconnect delay doubles to cap", () => {
  assert.deepEqual([0, 1, 2, 10].map(reconnectDelayMs), [1000, 2000, 4000, 30000]);
});

test("updates url follows page protocol", () => {
  assert.equal(updatesUrl({ protocol: "https:", host: "h" }, ""), "wss://h/updates");
  assert.equal(updatesUrl({ protocol: "http:", host: "h" }, "/api"), "ws://h/api/updates");
});

test("heartbeat stales nothing", () => {
  const stale = staleFor({ type: "heartbeat" });
  for (const key of [blotter, positions, marks(["1"])]) assert.equal(stale(key), false);
});

test("an unknown notice from a newer server stales nothing", () => {
  const stale = staleFor({ type: "something_new" } as unknown as UiNotice);
  assert.equal(stale(blotter), false);
});

test("watchdog outlasts two missed heartbeats", () => {
  assert.ok(WATCHDOG_MS > 2 * 15_000);
});

test("positions refetch on a timer even when live: the ladder moves with the clock", () => {
  // a feed dying or the venue closing sends no notice
  assert.equal(positionsRefetchMs(true), 30_000);
  assert.equal(positionsRefetchMs(false), 5000);
});
