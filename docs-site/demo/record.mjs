// Records the landing-page clip (docs-site/public/demo/platform.{webm,mp4,jpg})
// from the real web app, against the fake API in mock.mjs: every price, name
// and account in it is made up.
//
//   cd clients/web && OMS_URL=http://127.0.0.1:9 npx vite --port 5199 --strictPort &
//   cd docs-site/demo && npm install && npx playwright install chromium && npm run record
//
// Needs ffmpeg on PATH. The story: pick a stock, buy it, watch the fill, open
// the order's history, check the portfolio, set a risk limit and see an order
// refused by it, and the live venue connections (Alpaca and Binance).
import { chromium } from "playwright";
import { fileURLToPath } from "node:url";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fillOrder, installMock, prepareContext } from "./mock.mjs";
import * as st from "./studio.mjs";

const BASE = process.env.BASE ?? "http://localhost:5199";
const OUT = fileURLToPath(new URL("../public/demo/", import.meta.url));
const FRAMES = join(tmpdir(), "openoms-demo-frames");

const browser = await chromium.launch();
const context = await browser.newContext({
  viewport: st.VIEW,
  colorScheme: "dark",
  timezoneId: "America/New_York",
  locale: "en-US",
});
await prepareContext(context, { hideSampleBadge: true });
const page = await context.newPage();
page.setDefaultTimeout(10000);
await st.prepare(page);
const ctx = await installMock(page);
await page.goto(BASE + "/");
await page.getByRole("button", { name: "Search instrument" }).waitFor();
await page.mouse.move(st.VIEW.width / 2, st.VIEW.height / 2);
await st.wide(page, { ms: 0 });
await page.waitForTimeout(800);

const stop = await st.capture(page, FRAMES);
const hold = (ms) => page.waitForTimeout(ms);
const nav = async (path) => {
  // Client-side, like a click in the sidebar: no reload, the camera stays put.
  await page.evaluate((p) => {
    history.pushState({}, "", p);
    dispatchEvent(new PopStateEvent("popstate"));
  }, path);
};

// 1. Pick a stock.
await hold(300);
const search = page.getByRole("button", { name: "Search instrument" });
await st.focus(page, search, { pad: 260, max: 1.8, ms: 800 });
await st.click(page, search, { steps: 18 });
await page.getByPlaceholder("Symbol or name…").pressSequentially("ANT", { delay: 90 });
await hold(200);
await st.click(page, page.getByRole("option", { name: /ANT\s*Antlia Corp.*stock/ }), { steps: 14 });
await st.reset(page, { ms: 700 });
await hold(900);

// 2. Buy 300 at market.
const ticket = page.getByText("Order ticket", { exact: true }).locator("..");
await st.focus(page, ticket, { pad: 30, max: 1.7, ms: 700 });
const qty = page.getByRole("spinbutton").first();
await st.click(page, qty, { steps: 16 });
await qty.pressSequentially("300", { delay: 100 });
await st.click(page, page.getByRole("button", { name: "Review order" }), { steps: 16 });
await hold(350);
await st.click(page, page.getByRole("button", { name: "Confirm buy" }), { steps: 14 });
const filled = fillOrder(ctx, { routedMs: 600, partialMs: 1000, fullMs: 1200 });

// 3. The fill, live in the blotter.
const blotter = page.getByText("Blotter", { exact: true }).locator("..");
await st.focus(page, blotter, { pad: 20, max: 1.6, ms: 700 });
await filled;
await hold(1000);

// 4. Step back to the whole cockpit.
await st.wide(page, { ms: 800 });
await hold(900);

// 5. Order history: the filled orders, then one order's states as its timeline.
await st.reset(page, { ms: 500 });
await nav("/orders");
const filledTab = page.getByRole("tab", { name: "Filled" });
await filledTab.waitFor();
await st.focus(page, filledTab, { pad: 220, max: 1.5, ms: 600 });
await st.click(page, filledTab, { steps: 14 });
await hold(500);
const antRow = page.getByRole("row", { name: /ANT/ }).first();
await st.click(page, antRow, { steps: 16 });
const timeline = page.getByRole("dialog");
await timeline.getByText("order_filled").first().waitFor();
await st.focus(page, timeline, { pad: 10, max: 1.5, ms: 700 });
await hold(1800);
await page.keyboard.press("Escape");
await hold(300);

// 6. The portfolio: P&L and positions across venues.
await st.reset(page, { ms: 500 });
await nav("/portfolios");
const heading = page.getByText("Positions", { exact: true }).first();
const lastRow = page.getByRole("row", { name: /ETHUSDT/ }).first();
await lastRow.waitFor();
await st.focus(page, [heading, lastRow], { pad: 24, max: 1.6, ms: 700 });
await hold(1800);

// 7. Risk: the portfolio's limits and the kill switch, then an order over the limit.
await st.reset(page, { ms: 500 });
await nav("/admin/risk-limits");
const limitsRow = page.getByRole("row", { name: /GLOBAL-MACRO/ }).first();
await limitsRow.waitFor();
await st.focus(page, [page.getByText("Portfolio limits", { exact: true }), limitsRow], { pad: 30, max: 1.6, ms: 700 });
await hold(1400);
await page.mouse.move(st.VIEW.width - 160, 28, { steps: 18 }); // past the kill switch in the top bar
await hold(500);
await st.reset(page, { ms: 500 });
await nav("/");
await page.getByRole("button", { name: "Search instrument" }).click();
await page.getByPlaceholder("Symbol or name…").fill("ANT");
await page.getByRole("option", { name: /ANT\s*Antlia Corp.*stock/ }).click();
await hold(300);
await st.focus(page, ticket, { pad: 30, max: 1.7, ms: 700 });
const qty2 = page.getByRole("spinbutton").first();
await st.click(page, qty2, { steps: 14 });
await qty2.pressSequentially("1000", { delay: 90 });
await st.click(page, page.getByRole("button", { name: "Review order" }), { steps: 14 });
await hold(300);
await st.click(page, page.getByRole("button", { name: "Confirm buy" }), { steps: 12 });
const refused = page.locator("[data-sonner-toast]").filter({ hasText: "max_gross_exposure" });
await refused.waitFor();
await st.focus(page, refused, { pad: 60, max: 1.8, ms: 700 });
await hold(2000);
await page.keyboard.press("Escape");
await hold(200);

// 8. Connectivity: the live execution streams and the venue connections.
await st.reset(page, { ms: 500 });
await nav("/admin/broker-connections");
await page.getByRole("row", { name: /binance-testnet/ }).waitFor();
const streams = page.getByText("Live execution streams", { exact: false }).first();
await st.focus(page, [streams, page.getByRole("row", { name: /binance-testnet/ })], { pad: 30, max: 1.5, ms: 700 });
await hold(2000);

// Back out to where the loop starts.
await st.reset(page, { ms: 500 });
await nav("/");
await st.wide(page, { ms: 700 });
await hold(300);

const frames = await stop();
await browser.close();
console.log(`${frames.length} frames, ${(frames.at(-1).t - frames[0].t).toFixed(1)} s`);
st.encode(frames, { out: OUT });
st.poster(OUT, 3.5);
console.log(`wrote ${OUT}platform.{webm,mp4,jpg}`);
