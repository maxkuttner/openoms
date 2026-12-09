# Options view: design

Linear ERO-40 "Option View Overkill". Date: 2026-12-09. Base: v0.39.0 (branch `feat/options-view`).
Source of the look: the "Trade · options and futures" artboard of the OpenOMS UI Redesign.

## Intent

The Options tab works, but it is hard to use and it hides why prices are missing. A trader sees a long
scrolling row of expiries, no strike is marked at the money when the underlying has no live trade, and an
empty chain gives no reason. IBKR refuses lines (no OPRA subscription, a competing session) and the
browser never hears about it. The Trade header also says "IBKR · close 2026-12-04" while live quotes stream.

Approved scope (six points): a five-button expiry picker, an ATM fallback, a data status line, refused lines
reaching the web, the header price source fix, and a docs section.

## What exists today

- **Expiry row.** `OptionsMarket` in `clients/web/src/components/market/OptionsTab.tsx` (L46-L250) shows every listed expiry in a `ToggleGroup`. State: `chosenExpiry` (null = first listed).
- **ATM.** `Trade.tsx` (L127) passes `underlyingPrice={quote.quote.last}`. `headerQuote` (`marketStream.ts` L156) already falls back stream trade, bar, book mid, then `/marks` `mid`. It never uses the stored mark `price` (a close), so a closed market gives `null` and `atmIndex` finds nothing.
- **Chain quotes.** The socket `watch` message makes `ChainQuotes` (`src/market_stream.rs` L469) hold up to 50 ids at `Priority::Viewed` and send `{type:"quotes", items:[QuoteItem]}` at most once a second. An item is `{id, bid, ask, last, delayed}` and is built only from `MarkStore::get_any`. A contract with no mark sends nothing.
- **Refusals.** In `crates/gateway/src/connectors/ibkr_tws/client.rs` `quote_stream` (L1120) turns a refused line (`LINE_REFUSALS`: 200, 354, 10168, 10197) or any coded error into `TwsTick::Ended{code,message}`. `feed.rs run_lines` (L912) then calls `self.lines.refuse(id, refusal_reason(code, message))` on the process-wide `LineBook` (L213) and `observe`s level `None`. `feed::unsubscribed_reason(id)` reads the book. It is used by `pricing::price_all` (NoPrice reason), `mark_router` and `venue_sources_api::refusal`. **`ChainQuotes` does not read it**, so the chain socket never says "refused". The reason is a plain string; the code is inside the text only for codes without a fixed wording.
- **Plan level.** `plan_info` (`src/venue_sources_api.rs` L174) gives `{label, source, checked_at}` on `GET /admin/venue-sources` (admin only; web: `useVenueSources`, `dataPlans.ts`). The `data_plan_detect` job (`src/data_plans.rs`) fills it daily; observed lines also record evidence. The stream `status` frame carries `ProductStatus.delayed` per product, but only for the **underlying's** venue, and drops products the plan rules out. Options sit on another venue (`entry.venue`, OPRA), so that flag does not describe the chain.
- **Session.** The status frame can carry `session {tz, open, close}` (`Session::of(venue calendar)`), for the underlying's venue. There is no web helper that says "is it open now", and no calendar for OPRA. Calendars have no holiday data in the web.
- **Header.** `InstrumentHeader.tsx` `PriceSource` (L36) renders `priceLabel(markPriceFields(mark))` from the one-shot `/marks` query (`useInstrumentQuote`, L187). That row is a close when fetched (`mark_step "close"`) and is never replaced while the stream ticks, while the big price beside it comes from the stream. Two sources of truth: the label is wrong whenever the stream is live.
- **UI parts.** shadcn `popover.tsx`, `table.tsx`, `toggle-group.tsx`, `badge.tsx`, `alert.tsx` exist. **There is no `calendar.tsx`** and `react-day-picker` is not in `package.json`.
- **Docs.** `docs-site/src/content/docs/integrations/interactive-brokers.md` has "### Options" (L159) and "## Data plan" (L260). `concepts/market-data.mdx` has `#data-plans`.

## Design

### 1. Expiry picker

Pure module `clients/web/src/optionExpiries.ts` (no React, dates are `YYYY-MM-DD` strings, all maths in UTC):

- `QUICK_TARGETS = [{ tag: "Next" }, { tag: "1W", days: 7 }, { tag: "1M", months: 1 }, { tag: "3M", months: 3 }, { tag: "6M", months: 6 }]`: the one place that holds the targets.
- `quickExpiries(listed: string[], today: string): QuickExpiry[]` where `QuickExpiry = { tag, date }`. `listed` may be unsorted; it is sorted and de-duplicated first; dates before `today` are dropped. `Next` = the first listed date `>= today` (0DTE counts). Each other tag = the first listed date `>= today + target` (add days, or add months with the day clamped to the month end). A tag that has no listed date is left out. If a date was already taken by an earlier tag, the later tag is dropped (the earlier, shorter tag wins).
- `expiryLabel(tag, date)` gives `"1W · 12-18"` (`MM-DD`). `Next` shows `"Next · 12-09"`.
- `today` comes from the browser clock as a UTC date string, passed in (testable).

UI: five `Button`s (`variant` outline, the selected one default) in the old row's place. After them an "Other date…" `Button` opens a `Popover` with a shadcn `Calendar` (`mode="single"`). `disabled` is a function: enabled only for listed dates (`listed.has(toIso(day))`); month starts at the selected or first listed date. A picked date that is not one of the five quick dates shows as selected on the "Other date…" button (`Other · 2027-03-19`). A picked quick date highlights its quick button. `chosenExpiry` state stays; the picker only sets it.

Adding `Calendar` needs `react-day-picker` (the shadcn dependency). `npx shadcn@latest add calendar` writes `src/components/ui/calendar.tsx` and updates `package.json`. The `node_modules` symlink must get the package: install in the main checkout's web client, never stage the symlink.

### 2. Underlying price for ATM

Pure `underlyingReference(live, mark)` in `clients/web/src/optionExpiries.ts`'s sibling `underlyingPrice.ts`:

1. live mid: `(bid + ask) / 2` when both are `> 0` (header quote `bid`/`ask`), basis `"live mid"`.
2. live last: `quote.last` when the stream has produced one, basis `"live last"`.
3. stored mark: `mark.price` (the `/marks` row), basis `"close 12-04"` when `mark.step === "close"` (date from `close_date`), else `"last mark"`.

Returns `{ price, basis } | null`. Trade.tsx passes it to `OptionsTab` as `underlying` (replacing `underlyingPrice: number | null`). `headerQuote.last` already mixes trade, bar and book mid; the new order needs the "kind" of the price, so Task 4 reads `stream.trades[0]`, `stream.book`, `stream.bar` directly in the helper's input rather than reusing `last`. The header number does not change.

Chain: the row nearest `underlying.price` is the ATM row (`atmIndex`, already used). It gets `bg-muted` plus a left marker and `aria-current`. ITM cells get a light tint: calls with strike below the price, puts with strike above (`isInTheMoney`, already in `derivatives.ts`), class `bg-primary/5`. Theme tokens only, no hard colours. Quoted strikes (`QUOTED_STRIKES`) are chosen around the ATM index, so a close-based ATM now also gets live lines.

### 3. Data status line

Pure `clients/web/src/chainStatus.ts`:

```
type ChainState = "live" | "delayed" | "not_subscribed" | "closed" | "waiting" | "refused";
chainStatus({ lines, now }): { state, headline, detail, guidance }
```

Input per watched line: `{ quote?: ChainQuote }` (price fields, `delayed`, `refused`). Rules, first match wins:

1. **Refused**: at least one line has `refused`. Headline `"N lines refused: 354 not subscribed"` (group by code, most frequent first, meaning from the server text). If every refused code is 354 or 10168 the state is `not_subscribed` instead (same detail, name "Not subscribed"); other codes stay `refused` with `code + meaning`.
2. **Delayed**: some line has a price and all priced lines are `delayed`.
3. **Live**: some priced line is not delayed.
4. **Market closed**: no priced line and `usOptionsOpen(now)` is false.
5. **Waiting for prices**: otherwise (open, lines asked, no price yet).

`usOptionsOpen(now: Date)`: a simple check in `America/New_York` through `Intl.DateTimeFormat` parts: Monday to Friday, 09:30 to 16:00 (04:00 to 16:15 is not used). No holiday table: an open-hours guess on a holiday gives "Waiting for prices" rather than "closed", which is acceptable and is stated in the guidance. It is a UI hint, not a gate. (The server `Session` is for the underlying's venue and OPRA has no calendar; see Open points.)

Guidance: one line chosen by state: not subscribed or refused 354/10168 gives "Needs an OPRA subscription in IBKR Client Portal. Paper accounts must share market data with the live account."; 10197 gives "IBKR allows one market data session per user: close TWS or another API session."; 200 gives "IBKR has no such contract."; delayed gives "Delayed data (15 min). Subscribe to OPRA for live prices."; closed gives "US options trade 09:30 to 16:00 New York time."; waiting gives "Prices arrive after IBKR opens the lines."; live gives none. The plan label (`useVenueSources`, admin only) is shown as extra text `"Plan: Delayed · detected 2 h ago"` when it is available, using `planLine`; a non-admin simply has no plan text. The state never depends on the plan, only on line facts (the plan is days stale, lines are now).

Layout: a bar above the chain, `Alert`-like row with a state `Badge` (tone from existing theme: `text-buy`/`text-warn`/`text-sell`/muted), the headline, the underlying text `"Underlying 116.09 · live mid"` / `"· close 12-04"` and the guidance line.

### 4. Refusals to the browser

Smallest change: `ChainQuotes.changed()` already runs once a second for the watched ids. It reads one more value per id, the line refusal, and puts it in the item.

- **Gateway.** `LineBook` stores `Refusal { code: Option<i32>, reason: String }` instead of a bare `String` (`refuse(id, code, why)`; the line-limit refusal has `code: None`). `unsubscribed_reason(id)` keeps its signature (returns `.reason`) so pricing, mark_router and venue_sources_api do not change. New `pub fn line_refusal(id) -> Option<LineRefusal>` (`{code, message}`; `message` = the existing `refusal_reason` wording such as "IBKR: no market data subscription").
- **Core.** `QuoteItem` gains `refused: Option<Refused>`, `Refused { code: Option<i32>, message: String }`. `ChainQuotes` gets a lookup `fn(i64) -> Option<Refused>` (set in `new`; tests inject a fake). For each watched id `changed()` takes `mark` (may be absent) and the refusal; an item is sent when the (prices, delayed, refused) tuple differs from the last one sent, so a refused line with no mark sends `{bid:null, ask:null, last:null, delayed:false, refused:{...}}` once, and sends `refused:null` when the line later opens (the book clears on reconnect). The lookup is generic: any source that has a refusal can return it; only IBKR does today, so the production lookup calls `line_refusal` for the IBKR connector and returns `None` otherwise. It is not options-specific: the same frame item serves futures contracts.
- **Web.** `QuoteItem` type gains `refused: {code: number|null, message: string} | null` (absent counts as null); the `quotes` reducer already merges per id.

No new endpoint, no new socket message, no DB. The refusal appears at most one second after IBKR ends the line. If a refusal is not in the book (race: line open, refusal later) the next tick picks it up, since the tuple differs.

### 5. Header price source

`PriceSource` keeps its markup but takes a label from a new pure `headerPriceSource(mark, stream, now)` in `venueSources.ts` (sibling of `priceLabel`):

- If the stream has live evidence (`stream.book`, or `stream.trades[0]`, or `stream.bar`): text `"<source> · live"` or `"<source> · delayed"` (book `delayed`, else the product's `delayed`). `<source>` is the `/marks` row's source when its step is not `close`, else the first product of the stream `status` (rank order; the stream already drops unentitled products). Tone: `warn` when delayed. The hover lists the same lines as today plus `"Live stream"`.
- Else: the old `priceLabel` result, with the close shortened to `close 12-04` (year dropped when it is the current year; the full date stays in the hover).

The `/marks` query is not changed; the bug is the label ignoring the stream.

## Testing

- Rust: unit tests with fakes only. `LineBook` refusal storage; `ChainQuotes` with a fake lookup (refusal, no mark, clear, unchanged tuple sends nothing). No DB, no broker.
- Web: `node:test`, pure helpers (`optionExpiries`, `underlyingPrice`, `chainStatus`, `headerPriceSource`, reducer). UI parts are thin. No DOM test.
- Check by hand (owed, listed in the plan): an IBKR paper session without OPRA shows "Not subscribed"; a closed market with a stored close shows "Underlying ... close 12-04", the ATM row and "Market closed".

## Open points

1. **Calendar dependency.** `react-day-picker` is new. Needed by the approved shadcn Calendar.
2. **Plan level for OPRA is admin-only data.** The state is built from line facts; the plan label is extra for admins. A non-admin read endpoint is out of scope.
3. **Market hours.** A fixed New York 09:30 to 16:00 weekday check. No holidays, no early closes.
4. **`LineBook` is process-wide and IBKR-only.** The lookup is generic in the core, but only IBKR fills it.
5. **Header source name** for a live stream with a close-step mark comes from the first stream product; for a venue with several live products that is the preferred one, which may not be the one that sent the tick.
