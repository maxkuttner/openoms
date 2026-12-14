// Opens each demo screen against the fake OMS (mock.mjs) and saves screenshots.
// Usage: node shots.mjs [screen ...]   (screens: trade order portfolios options recon)
import { mkdirSync } from "node:fs";
import { chromium } from "playwright";
import { installMock, fillOrder, prepareContext } from "./mock.mjs";

const BASE = process.env.BASE ?? "http://localhost:5199";
const OUT = process.env.OUT ?? new URL("./shots/", import.meta.url).pathname;
mkdirSync(OUT, { recursive: true });
const want = new Set(process.argv.slice(2));
const run = (n) => want.size === 0 || want.has(n);

const browser = await chromium.launch();

async function open(name, path, fn) {
  const context = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark", timezoneId: "America/New_York", locale: "en-US" });
  await prepareContext(context);
  const page = await context.newPage();
  page.setDefaultTimeout(8000);
  const errors = [];
  page.on("pageerror", (e) => errors.push("PAGEERROR " + e.message));
  page.on("console", (m) => { if (m.type() === "error" && !/cannot be given refs/.test(m.text())) errors.push("CONSOLE " + m.text()); });
  const ctx = await installMock(page);
  await page.goto(BASE + path);
  await page.waitForTimeout(1500);
  try { await fn(page, ctx); } catch (e) { errors.push("SCRIPT " + e.message.split("\n")[0]); }
  console.log(`[${name}] errors:`, errors.length ? errors : "none", "| unmocked:", [...ctx.seen].join(", ") || "none");
  await context.close();
}

const shot = (page, name) => page.screenshot({ path: `${OUT}/${name}.png` });

// Pick ANT in the header search: click "Search instrument", type, click the result.
async function pickAnt(page) {
  await page.getByRole("button", { name: "Search instrument" }).click();
  await page.getByPlaceholder("Symbol or name…").fill("ANT");
  await page.getByRole("option", { name: /ANT\s*Antlia Corp/ }).click();
  await page.waitForTimeout(2500);
}

if (run("trade")) await open("trade", "/", async (page) => {
  await page.waitForTimeout(500);
  await shot(page, "01-trade-empty");
  await pickAnt(page);
  await shot(page, "02-trade-ant");
});

if (run("order")) await open("order", "/", async (page, ctx) => {
  await pickAnt(page);
  await page.getByRole("spinbutton").first().fill("300");
  await page.getByRole("button", { name: "Review order" }).click();
  await page.waitForTimeout(400);
  await shot(page, "03-order-confirm");
  await page.getByRole("button", { name: "Confirm buy" }).click();
  await page.waitForTimeout(700);
  await shot(page, "04-order-submitted");
  const done = fillOrder(ctx);
  await page.waitForTimeout(2600); await shot(page, "05-order-working");
  await page.waitForTimeout(1800); await shot(page, "06-order-partial");
  await done; await page.waitForTimeout(1200); await shot(page, "07-order-filled");
  await page.getByRole("tab", { name: "Positions" }).click();
  await page.waitForTimeout(800); await shot(page, "08-order-positions");
});

if (run("portfolios")) await open("portfolios", "/portfolios", async (page) => {
  await page.waitForTimeout(1500);
  await shot(page, "09-portfolios");
});

if (run("options")) await open("options", "/", async (page) => {
  await pickAnt(page);
  await page.getByRole("tab", { name: "Options" }).click();
  await page.waitForTimeout(2500);
  await shot(page, "10-options-chain");
  await page.getByRole("radio", { name: "Strategy" }).click();
  await page.waitForTimeout(500);
  await page.getByRole("button", { name: /Buy ANT\d{6}C00185000 at the ask/ }).click();
  await page.getByRole("button", { name: /Sell ANT\d{6}C00195000 at the bid/ }).click();
  await page.waitForTimeout(500);
  await shot(page, "11-options-strategy-mode");
  await page.getByRole("button", { name: "Open strategy ticket" }).click();
  await page.waitForTimeout(1500);
  await shot(page, "12-options-strategy-ticket");
});

if (run("recon")) await open("recon", "/admin/breaks", async (page) => {
  await page.waitForTimeout(800);
  await shot(page, "13-recon-breaks");
  // the per-connection reconciliation drawer, with a clean sweep
  await page.goto(BASE + "/admin/broker-connections");
  await page.waitForTimeout(1200);
  await page.getByRole("row", { name: /binance-testnet/ }).getByRole("button", { name: "Reconciliation" }).click();
  await page.waitForTimeout(800);
  await page.getByRole("button", { name: "Sweep now" }).click();
  await page.waitForTimeout(1200);
  await shot(page, "14-recon-sweep-clean");
});

await browser.close();
process.exit(0);
