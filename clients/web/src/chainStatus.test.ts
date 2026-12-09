import { test } from "node:test";
import assert from "node:assert/strict";
import type { ChainQuote } from "./marketStream.ts";
import { chainStatus, refusedSummary, usOptionsOpen } from "./chainStatus.ts";

const OPEN = new Date("2026-12-09T15:00:00Z");
const CLOSED = new Date("2026-12-09T22:00:00Z");
const q = (o: Record<string, unknown> = {}) => ({ bid: null, ask: null, last: null, delayed: false, ...o }) as ChainQuote;
const ref = (code: number | null, message = "IBKR: x") => q({ refused: { code, message } });

test("usOptionsOpen_is_true_inside_the_session", () => assert.equal(usOptionsOpen(OPEN), true));
test("usOptionsOpen_is_false_before_the_open", () => assert.equal(usOptionsOpen(new Date("2026-12-09T14:29:00Z")), false));
test("usOptionsOpen_is_true_at_the_open", () => assert.equal(usOptionsOpen(new Date("2026-12-09T14:30:00Z")), true));
test("usOptionsOpen_is_false_at_the_close", () => assert.equal(usOptionsOpen(new Date("2026-12-09T21:00:00Z")), false));
test("usOptionsOpen_is_false_on_saturday", () => assert.equal(usOptionsOpen(new Date("2026-12-12T15:00:00Z")), false));
test("usOptionsOpen_follows_daylight_saving", () => {
  assert.equal(usOptionsOpen(new Date("2026-07-08T13:30:00Z")), true);
  assert.equal(usOptionsOpen(new Date("2026-07-08T13:29:00Z")), false);
});

test("refused_354_everywhere_is_not_subscribed", () => {
  const s = chainStatus([ref(354), ref(354)], OPEN);
  assert.equal(s.state, "not_subscribed");
  assert.equal(s.headline, "2 lines refused: 354 not subscribed");
  assert.match(s.guidance ?? "", /OPRA/);
  assert.match(s.guidance ?? "", /paper/);
});
test("refused_10197_is_refused_with_code_and_meaning", () => {
  const s = chainStatus([ref(10197)], OPEN);
  assert.equal(s.state, "refused");
  assert.equal(s.headline, "1 line refused: 10197 competing session");
  assert.match(s.guidance ?? "", /one session/i);
});
test("mixed_codes_list_the_most_frequent_first", () => {
  const qs = [ref(10197), ref(354), ref(354), ref(354), ref(10197)];
  assert.equal(refusedSummary(qs), "5 lines refused: 354 not subscribed, 10197 competing session");
});
test("refusal_beats_a_priced_line", () => {
  const s = chainStatus([ref(354), q({ bid: 1 })], OPEN);
  assert.equal(s.state, "not_subscribed");
  assert.equal(s.headline, "1 line refused: 354 not subscribed");
});
test("unknown_code_uses_server_message", () => {
  assert.equal(refusedSummary([ref(999, "IBKR: odd thing")]), "1 line refused: 999 odd thing");
});

test("delayed_when_all_priced_lines_are_delayed", () =>
  assert.equal(chainStatus([q({ bid: 1, delayed: true }), q({ last: 2, delayed: true })], OPEN).state, "delayed"));
test("live_when_all_priced_lines_are_live", () => {
  const s = chainStatus([q({ bid: 1 }), q({ ask: 2 }), q()], OPEN);
  assert.equal(s.state, "live");
  assert.equal(s.guidance, null);
});
test("mixed_live_and_delayed_lines_read_delayed", () =>
  assert.equal(chainStatus([q({ bid: 1, delayed: true }), q({ ask: 2 })], OPEN).state, "delayed"));
test("a_line_with_no_price_does_not_count_as_priced", () =>
  assert.equal(chainStatus([q({ delayed: false }), q({ bid: 1, delayed: true })], OPEN).state, "delayed"));
test("closed_when_nothing_is_priced_outside_hours", () => assert.equal(chainStatus([], CLOSED).state, "closed"));
test("waiting_when_nothing_is_priced_inside_hours", () => assert.equal(chainStatus([q()], OPEN).state, "waiting"));
test("priced_after_hours_is_closed", () => {
  assert.equal(chainStatus([q({ last: 3 })], CLOSED).state, "closed");
  assert.equal(chainStatus([q({ last: 3, delayed: true })], CLOSED).state, "closed");
});
test("priced_inside_hours_is_live", () => assert.equal(chainStatus([q({ last: 3 })], OPEN).state, "live"));
test("refusal_beats_closed", () => assert.equal(chainStatus([ref(354)], CLOSED).state, "not_subscribed"));

test("null_code_shows_only_the_message", () => {
  const s = chainStatus([ref(null, "IBKR: line limit reached")], OPEN);
  assert.equal(s.headline, "1 line refused: line limit reached");
  assert.equal(s.state, "refused");
  assert.equal(s.guidance, null);
});
test("delayed_has_guidance", () =>
  assert.match(chainStatus([q({ bid: 1, delayed: true })], OPEN).guidance ?? "", /Subscribe to OPRA/));
test("10168_and_354_stay_not_subscribed", () =>
  assert.equal(chainStatus([ref(10168), ref(354)], OPEN).state, "not_subscribed"));
test("code_200_has_summary_and_guidance", () => {
  const s = chainStatus([ref(200)], OPEN);
  assert.equal(s.headline, "1 line refused: 200 no such contract");
  assert.match(s.guidance ?? "", /no such contract/);
});
test("usOptionsOpen_sunday_false_friday_1559_true", () => {
  assert.equal(usOptionsOpen(new Date("2026-12-13T15:00:00Z")), false);
  assert.equal(usOptionsOpen(new Date("2026-12-11T20:59:00Z")), true);
});
