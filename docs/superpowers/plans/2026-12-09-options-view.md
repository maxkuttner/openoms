# Options View Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Options tab picks an expiry with five quick buttons and a calendar, marks the at-the-money row even when the market is closed, says why prices are missing (live, delayed, not subscribed, closed, waiting, refused), and the Trade header names the source of the price it shows.

**Architecture:** The gateway line book keeps the refusal code. `ChainQuotes` adds a `refused` field to each quote item, so the existing `quotes` frame carries it to the browser. Pure web modules (`optionExpiries.ts`, `underlyingPrice.ts`, `chainStatus.ts`, `headerPriceSource` in `venueSources.ts`) hold all logic and have `node:test` tests. `OptionsTab.tsx` and `InstrumentHeader.tsx` only render them.

**Tech Stack:** Rust (gateway crate, axum WebSocket), React + TS with shadcn/ui (new `calendar` + `react-day-picker`), Astro docs.

**Spec:** `docs/superpowers/specs/2026-12-09-options-view-design.md`

## Global Constraints

- Build needs `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)` in front of every cargo command.
- No task needs a database or a broker. Rust tests are plain unit tests with fakes: `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms <filter>` and `cargo test -p gateway <filter>`. If a DB test is ever added, it runs only on a throwaway docker postgres (`OMS_TEST_DATABASE_URL`, `-- --ignored --skip real_docker`), never the `.env` database.
- Web tests: `cd clients/web && npm test` (`node --test src/*.test.ts`), pure helpers, no DOM. Typecheck: `npx tsc --noEmit` in `clients/web`.
- `clients/web/node_modules` is an untracked symlink. Never stage it (`git add` explicit paths only).
- UI: shadcn/ui and app theme tokens only (`bg-muted`, `text-buy`, `text-warn`, `text-sell`, `text-muted-foreground`). No hard colours.
- Dates are `YYYY-MM-DD` strings; all date maths in UTC.
- Code comments: short, plain, ASD-STE100 style. Simple code. No compat shims (single user, prerelease). No reference to the user's servers (public repo).
- Commit per task, conventional commits. After the last task run `graft build`.
- A release is a separate step. The docs-site publishes on push to main, but users install the latest release, and this change has user-facing docs. Tell the user a release is owed. Do not cut one.

## Review Focus

1. A refusal that never clears, or a quote item sent every second. -> Task 1 `unchanged_refusal_sends_nothing`, `refusal_clears_when_the_line_opens`.
2. A change to the signature or meaning of `unsubscribed_reason` (pricing, mark_router and `venue_sources_api` use it). -> Task 1 existing tests stay green.
3. Date edge cases: month-end clamp, 0DTE, duplicate targets, unsorted or past input, year change. -> Task 3 tests.
4. A status state that contradicts the data (delayed shown as live, closed shown while prices flow, refused hidden by a stale plan). -> Task 2 `chainStatus` tests.
5. Hours check wrong around DST or the weekend. -> Task 2 `usOptionsOpen_*` tests (UTC input, New York rule).
6. A header label that still says "close" while the stream is live. -> Task 5 `live_stream_beats_a_close_mark`.
7. A hard colour or a non-shadcn control. -> Tasks 3, 4 (read the diff).

---

### Task 1: Carry line refusals to the quote stream

**Files:**
- Modify: `crates/gateway/src/connectors/ibkr_tws/feed.rs` (`LineBook` L213-L232, `refusal_reason` L234, the `refuse` calls at L698, L704, L915; free fn `unsubscribed_reason` L252)
- Modify: `src/market_stream.rs` (`QuoteItem` L140, `ChainQuotes` L469-L522, `Sent` L483, tests in `mod tests` near L1245)
- Modify: `clients/web/src/marketStream.ts` (`QuoteItem` type) and `clients/web/src/marketStream.test.ts`
- Check: `docs/openapi.json` (run the drift test; the WebSocket frame is not in the spec, so no change is expected)

**Interfaces:**
- Produces (gateway): `pub struct LineRefusal { pub code: Option<i32>, pub message: String }`; `pub fn line_refusal(instrument_id: i64) -> Option<LineRefusal>` beside `unsubscribed_reason`. `LineBook::refuse(id, code: Option<i32>, why)`; the book stores `(Option<i32>, String)`. `unsubscribed_reason` keeps its signature and returns the message only.
- Produces (core): `pub struct Refused { pub code: Option<i32>, pub message: String }` (Serialize, Clone, PartialEq); `QuoteItem.refused: Option<Refused>`; `type RefusalLookup = fn(i64) -> Option<Refused>`; `ChainQuotes::new(owners, marks)` uses the real lookup, `ChainQuotes::with_refusals(owners, marks, lookup)` is for tests.
- Produces (web): `QuoteItem.refused?: { code: number | null; message: string } | null`; `ChainQuote` keeps `Omit<QuoteItem, "id">`.
- Behaviour:
  - A line refused with code 354 gives the item `{id, bid:null, ask:null, last:null, delayed:false, refused:{code:354, message:"IBKR: no market data subscription"}}`, sent once. A refusal with no code (the line-limit one) has `code: null`.
  - `changed()` compares `(bid, ask, last, delayed, refused)` with the last one sent; a change in any sends the item. A watched id with neither mark nor refusal sends nothing (as today).
  - The production lookup returns `line_refusal(id)` mapped to `Refused`. IBKR only today; the type is source-neutral.

- [ ] **Step 1: Write the failing tests**
  - `crates/gateway/.../feed.rs` `mod tests`: `line_refusal_keeps_the_code` (after `fake.tick(AAPL, Ended{Some(354), ..})` and `until(...)`, `line_refusal(1)` is `Some{code:Some(354), message:"IBKR: no market data subscription"}` and `unsubscribed_reason(1)` is the same message); `line_limit_refusal_has_no_code` (a refusal made with `LINE_LIMIT_REASON` gives `code: None`). Existing `a_refused_line_is_reported_and_frees_its_slot` stays green.
  - `src/market_stream.rs` `mod tests` (fake lookup is a `fn` reading a `static Mutex<HashMap<i64, Refused>>`, or a thread-local; reset per test): `refused_line_without_a_mark_sends_the_refusal`, `unchanged_refusal_sends_nothing` (two `changed()` calls: second is `None`), `refusal_clears_when_the_line_opens` (lookup returns `None` and a mark exists: item with `refused: None` and the price), `no_mark_and_no_refusal_sends_nothing`, `refusal_without_a_code_serialises_null`. The existing `ChainQuotes` tests keep passing with `new`.
  - `clients/web/src/marketStream.test.ts`: `quotes_frame_keeps_the_refusal_and_a_later_frame_clears_it` (reducer merges per id; a frame with `refused: null` replaces the earlier refusal).

- [ ] **Step 2: Run, expect failure** `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test -p gateway line_refusal` and `... cargo test --bin oms market_stream` and `cd clients/web && npm test` -> FAIL (missing items).

- [ ] **Step 3: Implement.** Keep it small. `LineBook(Mutex<HashMap<i64, (Option<i32>, String)>>)`. In `run_lines` the coded branch passes `Some(code)`; the line-limit refusals pass `None`. `ChainQuotes` keeps a `RefusalLookup` field; the `Sent` tuple grows one slot (`Option<Refused>`), so make `Sent` a small struct if the tuple gets hard to read. Short comments only. Run `graft callers unsubscribed_reason` first to confirm the three callers need no change.

- [ ] **Step 4: Run, expect pass** the same commands, then `OPENSSL_ROOT_DIR=$(brew --prefix openssl@3) cargo test --bin oms openapi` (drift test) and `cargo clippy --bin oms -p gateway`; fix warnings in the touched code.

- [ ] **Step 5: Commit** `feat(market): carry IBKR line refusals in the chain quote frames`

---

### Task 2: Pure status helpers (chain state and market hours)

**Files:**
- Create: `clients/web/src/chainStatus.ts`, `clients/web/src/chainStatus.test.ts`

**Interfaces:**
- Produces:
  - `export type ChainState = "live" | "delayed" | "not_subscribed" | "closed" | "waiting" | "refused"`.
  - `export type ChainStatus = { state: ChainState; label: string; headline: string; guidance: string | null; tone: "buy" | "warn" | "sell" | "muted" }`.
  - `export function usOptionsOpen(now: Date): boolean`: weekday, 09:30 up to (not including) 16:00 in `America/New_York`, read with `Intl.DateTimeFormat("en-US", { timeZone, weekday, hour, minute, hourCycle: "h23" }).formatToParts`. No holiday table.
  - `export function chainStatus(quotes: ChainQuote[], now: Date): ChainStatus` where `quotes` holds the items of the watched ids (an id with no item yet is simply absent) and the number of ids asked is the caller's business (empty `quotes` = waiting or closed).
  - `export function refusedSummary(quotes): string | null`: `"3 lines refused: 354 not subscribed"`; several codes: `"5 lines refused: 354 not subscribed, 10197 competing session"`, most frequent first. Wording after the code is the server `message` with a leading `IBKR: ` removed and shortened by a small `CODE_WORDS` map (354, 10168 `not subscribed`, 10197 `competing session`, 200 `no such contract`), else the server message.
  - `export const GUIDANCE: Record<...>` one line per state / code (texts in the spec section 3).
- Behaviour (first match wins):
  1. some quote has `refused`: state `not_subscribed` when every refused code is 354 or 10168, else `refused`; headline = `refusedSummary`; guidance by the most frequent code (354/10168: OPRA in IBKR Client Portal and paper accounts must share market data; 10197: one session per IBKR user; 200: no such contract).
  2. any priced quote (a `bid`, `ask` or `last` that is not null) and all priced quotes `delayed`: `delayed`.
  3. any priced quote: `live` (guidance null).
  4. nothing priced and `!usOptionsOpen(now)`: `closed`, guidance "US options trade 09:30 to 16:00 New York time. Prices show the last close."
  5. else `waiting`.

- [ ] **Step 1: Write the failing tests** in `chainStatus.test.ts` (all `now` values are fixed UTC instants):
  - `usOptionsOpen_is_true_inside_the_session` (Wed 2026-12-09 15:00Z = 10:00 ET), `_is_false_before_the_open` (14:29Z = 09:29 ET), `_is_true_at_the_open` (14:30Z), `_is_false_at_the_close` (21:00Z = 16:00 ET), `_is_false_on_saturday`, `_follows_daylight_saving` (2026-07-08 13:30Z = 09:30 EDT is open; 13:29Z closed).
  - `refused_354_everywhere_is_not_subscribed` (state, headline `"2 lines refused: 354 not subscribed"`, guidance mentions OPRA and paper), `refused_10197_is_refused_with_code_and_meaning`, `mixed_codes_list_the_most_frequent_first`, `refusal_beats_a_priced_line` (one refused, one priced: still refused, the headline counts only refused).
  - `delayed_when_all_priced_lines_are_delayed`, `live_when_any_priced_line_is_live`, `a_line_with_no_price_does_not_count_as_priced`.
  - `closed_when_nothing_is_priced_outside_hours`, `waiting_when_nothing_is_priced_inside_hours`, `closed_but_priced_is_live` (prices beat the clock).

- [ ] **Step 2: Run, expect a compile failure** `cd clients/web && node --test src/chainStatus.test.ts` -> FAIL (module missing).

- [ ] **Step 3: Implement.** Plain functions, no clock inside (`now` is passed). Import only types from `marketStream.ts` (`import type`, `.ts` suffix as other pure modules do).

- [ ] **Step 4: Run, expect pass** the same command, then `npm test` and `npx tsc --noEmit`.

- [ ] **Step 5: Commit** `feat(web): pure chain data status and US options hours helpers`

---

### Task 3: Expiry picker with quick buttons and calendar

**Files:**
- Create: `clients/web/src/optionExpiries.ts`, `clients/web/src/optionExpiries.test.ts`
- Create (shadcn add): `clients/web/src/components/ui/calendar.tsx`; Modify: `clients/web/package.json` and the lockfile (`react-day-picker`)
- Modify: `clients/web/src/components/market/OptionsTab.tsx` (the expiry row at L167-L171 and its imports)

**Interfaces:**
- Produces (`optionExpiries.ts`):
  - `export const QUICK_TARGETS: { tag: string; days?: number; months?: number }[]` = Next (none), 1W (7 days), 1M (1 month), 3M (3 months), 6M (6 months).
  - `export type QuickExpiry = { tag: string; date: string }`.
  - `export function quickExpiries(listed: string[], today: string): QuickExpiry[]`.
  - `export function addMonths(date: string, n: number): string` (UTC, day clamped to the month end: 2026-01-31 + 1 month = 2026-02-28).
  - `export function quickLabel(q: QuickExpiry): string` -> `"1W · 12-18"` (`MM-DD`), and `export function todayUtc(now?: Date): string`.
- Behaviour:
  - `listed` is sorted and de-duplicated; dates before `today` are dropped. `Next` = first date `>= today` (today counts: 0DTE). `1W` = first `>= today + 7 days`; `1M` / `3M` / `6M` = first `>= addMonths(today, n)`.
  - A tag with no date is left out. A date already taken by an earlier tag is not shown again (the earlier tag keeps it).
  - UI: five outline `Button`s from `quickExpiries` (the chosen one `variant="default"`), then an "Other date…" `Button` in a `Popover` with `Calendar mode="single"`: `selected` = the chosen date, `defaultMonth` = chosen or first listed, `disabled={(d) => !listed.has(iso(d))}` (local-date to ISO without time zone drift: build from `getFullYear/getMonth/getDate`), `onSelect` sets the expiry, resets the root (as today) and closes the popover. If the chosen date is not one of the quick dates the "Other date…" button reads `Other · 2027-03-19` and is `default`. The ToggleGroup of all expiries goes.

- [ ] **Step 1: Write the failing tests** in `optionExpiries.test.ts`:
  - `next_is_today_when_a_0dte_is_listed`, `next_skips_past_dates`, `one_week_is_the_first_date_at_least_seven_days_out` (listed 12-14, 12-16, 12-18; today 12-09: 1W = 12-16), `one_week_target_equal_to_a_listed_date_counts` (12-16 exactly).
  - `months_clamp_to_the_month_end` (`addMonths("2026-01-31", 1)` = `2026-02-28`; `2024-01-31` + 1 = `2024-02-29`; `2026-11-30` + 3 = `2027-02-28`), `months_cross_the_year`.
  - `duplicate_targets_keep_the_earlier_tag` (only 12-09 and 03-20 listed: Next 12-09, 1W 03-20? no: Next 12-09, 1W -> 03-20, 1M -> 03-20 dropped, 3M -> 03-20 dropped, 6M none; assert exact list).
  - `tags_with_no_date_are_left_out`, `unsorted_and_duplicate_input_is_handled`, `empty_list_gives_no_buttons`, `all_dates_in_the_past_give_no_buttons`.
  - `quickLabel_is_tag_and_month_day`, `todayUtc_uses_utc_not_local` (a `Date` at 2026-12-09T23:30:00Z gives `2026-12-09`; 2026-12-10T00:30:00Z gives `2026-12-10`).

- [ ] **Step 2: Run, expect a compile failure** `cd clients/web && node --test src/optionExpiries.test.ts` -> FAIL.

- [ ] **Step 3: Implement the helper**, then add the shadcn Calendar: `cd clients/web && npx shadcn@latest add calendar` (accept the project's `components.json`; it adds `react-day-picker`). Check the generated file uses theme tokens and the existing `Button` variants; do not restyle it. The shared `node_modules` symlink: the install must also land where the symlink points; report it if `npm install` writes outside the worktree. Then edit `OptionsTab.tsx`: compute `quick = quickExpiries(entry.expiries, todayUtc())` once per render with `useMemo` on `entry.expiries`; keep `expiry` selection logic unchanged.

- [ ] **Step 4: Run, expect pass** `npm test`, `npx tsc --noEmit`, `npm run build` (or the repo's web build script) to check the Calendar compiles. Look at it in the browser if a dev OMS is running (hand check): quick buttons show, the calendar greys out unlisted days, a picked far date marks "Other date…".

- [ ] **Step 5: Commit** `feat(web): five quick expiry buttons and a calendar for other dates` (stage `package.json`, the lockfile, `calendar.tsx`, the helper and test, `OptionsTab.tsx`; not `node_modules`).

---

### Task 4: ATM fallback, ATM and ITM styling, status line

**Files:**
- Create: `clients/web/src/underlyingPrice.ts`, `clients/web/src/underlyingPrice.test.ts`
- Modify: `clients/web/src/components/market/OptionsTab.tsx` (props, ATM and ITM classes, status line), `clients/web/src/components/market/DerivativesListing.tsx` (only if the chain table cells live there; check with `graft ask "option chain table row ATM"`), `clients/web/src/pages/trading/Trade.tsx` (L127 prop)
- Modify: `clients/web/src/derivatives.test.ts` only if `atmIndex` or `isInTheMoney` changes (they should not)

**Interfaces:**
- Produces (`underlyingPrice.ts`):
  - `export type UnderlyingRef = { price: number; basis: string }`; `basis` is `"live mid"`, `"live last"`, `"close 12-04"` or `"last mark"`.
  - `export function underlyingRef(input: { bid: number | null; ask: number | null; liveLast: number | null; mark: { price: number | null; step: "mid" | "last" | "close" | null; close_date: string | null } | null }): UnderlyingRef | null`.
  - `export function shortDate(iso: string): string` (`MM-DD`), shared with `quickLabel` (move it here or into `optionExpiries.ts`, one copy).
- Behaviour: first of live mid (`bid` and `ask` both `> 0`), `liveLast` (a trade, bar or book mid taken from the stream: `stream.trades[0]?.p ?? stream.bar?.close`), then `mark.price` (`step "close"` gives `close <MM-DD of close_date>`, else `last mark`). `null` when none.
- `OptionsTab` props: `underlying: { id, symbol }` stays; `underlyingPrice: number | null` becomes `underlyingRef: UnderlyingRef | null`. `Trade.tsx` builds it with `underlyingRef({ bid: stream.book?.bids[0]?.price ?? quote.mark?.bid, ... })` (use `quote.quote.bid/ask` from `headerQuote` for bid and ask, `stream.trades[0]?.p ?? stream.bar?.close ?? null` for `liveLast`, `quote.mark` for the mark). The header number is unchanged.
- UI: the ATM row (`atmIndex` over the shown strikes with `underlyingRef.price`) gets `bg-muted font-medium`, a left border `border-l-2 border-primary` and `aria-current="true"`. ITM cells (`isInTheMoney`) get `bg-primary/5`. Keep the shadcn `Table` and its cell components. The status line sits above the table: a `Badge` for `ChainStatus.label` (tone class from `tone`), the headline, `Underlying 116.09 · live mid` (`num` class) or `Underlying · no price`, and the guidance line in `text-xs text-muted-foreground`. Inputs: the `quotes` of the watched ids from `stream.quotes` (the ids the tab already watches), `now` from a 1 s `useState` ticker or the tab's existing tick. Plan text (optional): `useVenueSources()` when the user is an admin (reuse how other pages gate it; if that is not simple, skip the plan text and say so in the commit body) and `planLine` from `dataPlans.ts` for the row whose venue is `entry.venue`.

- [ ] **Step 1: Write the failing tests** in `underlyingPrice.test.ts`: `live_mid_wins_over_last_and_mark`, `a_one_sided_book_falls_to_last` (bid only), `zero_or_negative_sides_are_ignored`, `last_wins_over_a_stored_mark`, `close_mark_is_used_with_its_date` (`price 116.09`, `close_date "2026-12-04"` gives basis `close 12-04`), `non_close_mark_is_a_last_mark`, `nothing_gives_null`, `shortDate_drops_the_year`.

- [ ] **Step 2: Run, expect a compile failure** `cd clients/web && node --test src/underlyingPrice.test.ts` -> FAIL.

- [ ] **Step 3: Implement** the helper, the `Trade.tsx` wiring and the `OptionsTab` render. Keep every colour a theme token. Do not change which strikes get live lines except that `QUOTED_STRIKES` now centres on the ATM index from the new price.

- [ ] **Step 4: Run, expect pass** `npm test`, `npx tsc --noEmit`, web build. Hand check (owed, needs a running OMS): market closed, an underlying with a stored close shows "Underlying 116.09 · close 12-04", the ATM row is marked, the state reads "Market closed" or "Not subscribed" without OPRA.

- [ ] **Step 5: Commit** `feat(web): ATM from the stored close, ATM and ITM shading, chain data status line`

---

### Task 5: Header price source and docs

**Files:**
- Modify: `clients/web/src/venueSources.ts` (new `headerPriceSource`), `clients/web/src/venueSources.test.ts`
- Modify: `clients/web/src/components/trading/InstrumentHeader.tsx` (`PriceSource`, L36-L68, takes the stream; call site L220), `clients/web/src/pages/trading/Trade.tsx` (pass `stream` to `InstrumentHeader` if it is not a prop yet; `useInstrumentQuote` already gets it)
- Modify: `docs-site/src/content/docs/integrations/interactive-brokers.md` (new "### Getting option prices from IBKR" after "### Options", before "### Currencies, P&L and limits"), `docs-site/src/content/docs/trade/order-entry.md` (one sentence under "Options and Futures tabs": expiry buttons, status line, link to the IBKR section)

**Interfaces:**
- Produces: `export function headerPriceSource(mark: MarkRowLike | null, stream: { book: {delayed:boolean}|null; trades: unknown[]; bar: unknown|null; status: {products: {label: string; delayed: boolean}[]}|null }, now: Date): { sub: string; tone: WarningTone; details: string[] }`.
- Behaviour:
  - Stream is live when `book`, a trade or `bar` is present. Source name: the `/marks` row's source when its step is not `close` (`sourceName`), else the first `status.products` label, else `"live"` alone. Text `"<source> · live"`, or `"<source> · delayed"` when the book says `delayed` (else the first product's `delayed`). Tone `warn` when delayed, else `muted`. Details: the old `priceDetails` lines (when a mark exists) plus `"Live stream"`.
  - Not live: the old `priceLabel`, but a close reads `close 12-04` (current year dropped; full date stays in `details`).
  - No mark and no stream: `"No price"` as today (the `InstrumentHeader` keeps its Data feeds link).
- Docs section "Getting option prices from IBKR" (a checklist, short lines, no marketing): 1. The IBKR user needs a US options data subscription (OPRA) in IBKR Client Portal (Settings, Market Data Subscriptions). 2. Paper accounts: turn on "Share real-time market data subscription with paper trading account" in Client Portal, and the paper user must be the one the OMS connects as. 3. One market data session per IBKR user: close TWS, Client Portal trading or another API client that uses the same user, or IBKR refuses the line (error 10197). 4. US options trade 09:30 to 16:00 New York time; outside it the chain shows the last close and no live prices. 5. Read the status line above the chain: Live, Delayed, Not subscribed (354 and 10168), Market closed, Waiting for prices, Refused (code and meaning). Also: the Data feeds page and the connection's Data plan section show what the OMS learned (`data_plan_detect` runs daily; observed lines update it). Link to `/concepts/market-data/#data-plans`. Keep the IBKR error wording true to the code: 354 not subscribed, 10168 not subscribed and delayed data not enabled, 10197 competing live session, 200 no such contract.

- [ ] **Step 1: Write the failing tests** in `venueSources.test.ts`: `live_stream_beats_a_close_mark` (mark step close, stream with a book: `sub` is `IBKR · live`, no "close"), `delayed_book_says_delayed_and_warns`, `a_live_mark_keeps_its_own_source_name`, `no_stream_keeps_the_close_label_short` (`close 12-04` for `2026-12-04` in 2026; a close from last year keeps the year), `no_mark_and_a_live_stream_uses_the_first_product`, `no_mark_and_no_stream_says_no_price`.

- [ ] **Step 2: Run, expect failure** `cd clients/web && node --test src/venueSources.test.ts` -> FAIL.

- [ ] **Step 3: Implement** `headerPriceSource` beside `priceLabel`; switch `PriceSource` to it (same tooltip markup). Write the docs section and the one sentence in `order-entry.md`. Check the docs build if available: `cd docs-site && npm run build` (skip when the docs-site has no installed deps; say so).

- [ ] **Step 4: Run, expect pass** `npm test`, `npx tsc --noEmit`; docs build if run. Hand check (owed): with live quotes streaming the header reads `IBKR · live`; with the market closed it reads `IBKR · close 12-04`.

- [ ] **Step 5: Commit** `fix(web): the Trade header names the source of the shown price; docs: option prices from IBKR`. Then run `graft build` and tell the user a release is owed (docs and UI change).
