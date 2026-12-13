// Records the landing-page clip (docs-site/public/demo/platform.{webm,mp4,jpg})
// from the real web app, against the fake API in mock.mjs: every price, name
// and account in it is made up.
//
//   cd clients/web && OMS_URL=http://127.0.0.1:9 npx vite --port 5199 --strictPort &
//   cd docs-site/demo && npm install && npx playwright install chromium && npm run record
//
// Needs ffmpeg on PATH. The story: pick a stock, buy it, watch the fill,
// build an options spread, check the portfolio, sweep the venue for breaks.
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

// 4. Step back to the whole cockpit, then into its options chain.
await st.wide(page, { ms: 800 });
await page.getByRole("button", { name: "Search instrument" }).click();
await page.getByPlaceholder("Symbol or name…").fill("ANT");
await page.getByRole("option", { name: /ANT\s*Antlia Corp.*stock/ }).click();
await hold(300);
await st.click(page, page.getByRole("tab", { name: "Options" }), { steps: 16 });
await hold(300);
await st.reset(page, { ms: 700 });

// 5. A bull call spread and its payoff.
await st.click(page, page.getByRole("radio", { name: "Strategy" }), { steps: 16 });
await st.click(page, page.getByRole("button", { name: /Buy ANT\d{6}C00185000 at the ask/ }), { steps: 16 });
await st.click(page, page.getByRole("button", { name: /Sell ANT\d{6}C00195000 at the bid/ }), { steps: 12 });
await hold(200);
await st.click(page, page.getByRole("button", { name: "Open strategy ticket" }), { steps: 16 });
await hold(200);
const strategy = page.getByText(/^Strategy \(2 legs\)/).locator("..");
await st.focus(page, strategy, { pad: 40, max: 2.0, ms: 800 });
await page.mouse.move(st.VIEW.width * 0.18, st.VIEW.height * 0.45, { steps: 16 });
await hold(1200);

// 6. The portfolio: P&L and positions across venues.
await st.reset(page, { ms: 500 });
await nav("/portfolios");
const heading = page.getByText("Positions", { exact: true }).first();
const lastRow = page.getByRole("row", { name: /ETHUSDT/ }).first();
await lastRow.waitFor();
await st.focus(page, [heading, lastRow], { pad: 24, max: 1.6, ms: 700 });
await hold(1600);

// 7. Reconciliation: sweep the venue, nothing out of line.
await st.reset(page, { ms: 500 });
await nav("/admin/broker-connections");
const row = page.getByRole("row", { name: /ibkr-paper/ });
await row.waitFor();
await st.click(page, row.getByRole("button", { name: "Reconciliation" }), { steps: 16 });
await hold(400);
const sweep = page.getByRole("button", { name: "Sweep now" });
await st.focus(page, sweep, { pad: 200, max: 1.6, ms: 700 });
await st.click(page, sweep, { steps: 14 });
await page.getByText("Sweep report", { exact: false }).waitFor();
await hold(1500);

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
