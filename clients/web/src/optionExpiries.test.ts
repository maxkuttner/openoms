import { test } from "node:test";
import assert from "node:assert/strict";
import { addMonths, quickExpiries, fromIso, quickLabel, toIso, todayNy } from "./optionExpiries.ts";

const T = "2026-12-09";
const tags = (l: string[], t = T) => quickExpiries(l, t).map((q) => `${q.tag}:${q.date}`);

test("next_is_today_when_a_0dte_is_listed", () => {
  assert.equal(quickExpiries(["2026-12-09", "2026-12-11"], T)[0]?.date, "2026-12-09");
});
test("next_skips_past_dates", () => {
  assert.deepEqual(quickExpiries(["2026-12-01", "2026-12-11"], T)[0], { tag: "Next", date: "2026-12-11" });
});
test("one_week_is_the_first_date_at_least_seven_days_out", () => {
  const q = quickExpiries(["2026-12-14", "2026-12-16", "2026-12-18"], T);
  assert.equal(q.find((x) => x.tag === "1W")?.date, "2026-12-16");
});
test("one_week_target_equal_to_a_listed_date_counts", () => {
  const q = quickExpiries(["2026-12-10", "2026-12-16"], T);
  assert.equal(q.find((x) => x.tag === "1W")?.date, "2026-12-16");
});
test("months_clamp_to_the_month_end", () => {
  assert.equal(addMonths("2026-01-31", 1), "2026-02-28");
  assert.equal(addMonths("2024-01-31", 1), "2024-02-29");
  assert.equal(addMonths("2026-11-30", 3), "2027-02-28");
});
test("months_cross_the_year", () => {
  assert.equal(addMonths("2026-12-09", 1), "2027-01-09");
  assert.equal(addMonths("2026-12-09", 6), "2027-06-09");
});
test("duplicate_targets_keep_the_earlier_tag", () => {
  assert.deepEqual(tags(["2026-12-09", "2027-03-20"]), ["Next:2026-12-09", "1W:2027-03-20"]);
});
test("tags_with_no_date_are_left_out", () => {
  assert.deepEqual(tags(["2026-12-11", "2027-02-19"]), ["Next:2026-12-11", "1W:2027-02-19"]);
  assert.deepEqual(tags(["2026-12-11", "2027-01-15", "2027-03-19"]),
    ["Next:2026-12-11", "1W:2027-01-15", "3M:2027-03-19"]);
});
test("unsorted_and_duplicate_input_is_handled", () => {
  assert.deepEqual(tags(["2026-12-18", "2026-12-11", "2026-12-18", "2026-12-11"]),
    ["Next:2026-12-11", "1W:2026-12-18"]);
});
test("empty_list_gives_no_buttons", () => assert.deepEqual(quickExpiries([], T), []));
test("all_dates_in_the_past_give_no_buttons", () => assert.deepEqual(quickExpiries(["2026-12-01", "2026-12-08"], T), []));
test("quickLabel_is_tag_and_month_day", () => {
  assert.equal(quickLabel({ tag: "1W", date: "2026-12-18" }), "1W · 12-18");
});
test("todayNy_follows_the_new_york_date", () => {
  assert.equal(todayNy(new Date("2026-12-10T03:30:00Z")), "2026-12-09");
  assert.equal(todayNy(new Date("2026-12-10T05:30:00Z")), "2026-12-10");
  assert.equal(todayNy(new Date("2026-07-10T03:30:00Z")), "2026-07-09");
});
test("toIso_and_fromIso_round_trip_local_parts", () => {
  assert.equal(toIso(new Date(2026, 0, 5)), "2026-01-05");
  assert.equal(toIso(new Date(2026, 11, 31, 23, 59)), "2026-12-31");
  assert.equal(toIso(fromIso("2027-03-19")), "2027-03-19");
  assert.equal(fromIso("2027-03-19").getDate(), 19);
});
