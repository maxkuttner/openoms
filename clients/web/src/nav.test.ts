import { test } from "node:test";
import assert from "node:assert/strict";
import {
  type NavGroup, ADMIN_GROUP, ADMIN_TABS, ACCOUNT_PAGES, TRADE_GROUP, type NavItem, adminRouteAllowed, adminTabFor, commandItems, legacyRedirect, pageFor, sidebarFor,
} from "./nav.ts";

test("trade group is Trade entry, Strategies, API", () =>
  assert.deepEqual(TRADE_GROUP.pages.map((p) => [p.title, p.path]), [["Trade entry", "/"], ["Strategies", "/strategies"], ["API Keys", "/api"]]));
const shape = (items: NavItem[]) => items.map((i) => ("pages" in i ? [i.id, ...i.pages.map((p) => p.path)] : i.path));
const flat = (items: NavItem[]) => items.flatMap((i) => ("pages" in i ? i.pages : [i]));
test("sidebar order for a non-admin", () =>
  assert.deepEqual(shape(sidebarFor(false)), [
    ["trade", "/", "/strategies", "/api"], ["portfolios", "/portfolios", "/allocations"], ["orders", "/orders"],
    ["post-trade", "/statements", "/tca"], "/jobs", "/events",
  ]));
test("admin sidebar ends with the Admin group", () => {
  const ids = sidebarFor(true).map((i) => i.id);
  assert.deepEqual(ids, ["trade", "portfolios", "orders", "post-trade", "jobs", "events", "admin"]);
});
test("sidebar labels", () => {
  const g = sidebarFor(false, true).filter((i): i is NavGroup => "pages" in i);
  assert.deepEqual(g.flatMap((x) => x.pages).map((p) => p.label ?? p.title), [
    "Trade entry", "Strategies", "API Keys", "All portfolios", "Allocations", "History", "Approvals", "Statements", "Execution quality",
  ]);
});
test("every page path is in the sidebar exactly once", () => {
  const paths = flat(sidebarFor(false, true)).map((p) => p.path).sort();
  assert.deepEqual(paths, ["/", "/allocations", "/api", "/approvals", "/events", "/jobs", "/orders", "/portfolios", "/statements", "/strategies", "/tca"]);
  assert.equal(new Set(paths).size, paths.length);
});
test("admin group deep-links each admin tab's first page", () =>
  assert.deepEqual(ADMIN_GROUP.pages.map((p) => [p.title, p.path]), [
    ["Organisation", "/admin/users"], ["Trading", "/admin/portfolios"], ["Connectivity", "/admin/broker-connections"], ["Reconciliation", "/admin/breaks"], ["Security", "/admin/sign-in"],
  ]));
test("non-admin sidebar has no Admin group", () => {
  assert.ok(!sidebarFor(false).some((i) => i.id === "admin"));
  assert.ok(sidebarFor(true).some((i) => i.id === "admin"));
  assert.ok(commandItems(false).every((p) => !p.path.startsWith("/admin")));
});
test("legacy paths map to new pages", () => {
  assert.equal(legacyRedirect("/positions"), "/portfolios");
  assert.equal(legacyRedirect("/reported"), "/strategies");
  assert.equal(legacyRedirect("/orders"), null);
});
test("strategies page is reachable by everyone", () => {
  assert.equal(pageFor("/strategies")?.title, "Strategies");
  assert.ok(commandItems(false).some((p) => p.path === "/strategies"));
});
test("account pages are settings only; /access is the refused-sign-in landing, not a page to visit", () => {
  assert.deepEqual(ACCOUNT_PAGES.map((p) => p.path), ["/settings"]);
  assert.ok(commandItems(true).every((p) => p.path !== "/access"));
});
test("admin tabs group the fourteen admin pages", () => {
  assert.deepEqual(ADMIN_TABS.map((t) => t.title), ["Organisation", "Trading", "Connectivity", "Reconciliation", "Security"]);
  assert.equal(ADMIN_TABS.flatMap((t) => t.pages).length, 14);
  assert.deepEqual(ADMIN_TABS[0].pages.map((p) => p.title), ["Users", "Groups"]);
  assert.deepEqual(ADMIN_TABS[1].pages.map((p) => p.title), ["Portfolios", "Strategies", "Risk limits", "Compliance", "Instruments", "Currencies", "API Keys"]);
  assert.deepEqual(ADMIN_TABS[3].pages.map((p) => p.path), ["/admin/breaks"]);
});
test("tab lookup", () => {
  assert.equal(adminTabFor("/admin/data-feeds")?.id, "connectivity");
  assert.equal(adminTabFor("/admin/risk-limits/")?.id, "setup");
  assert.equal(adminTabFor("/admin/api")?.id, "setup");
  assert.equal(adminTabFor("/positions"), null);
});
test("non-admin may not open admin routes", () => {
  assert.equal(adminRouteAllowed("/admin/users", false), false);
  assert.equal(adminRouteAllowed("/admin", false), false);
  assert.equal(adminRouteAllowed("/admin/users", true), true);
  assert.equal(adminRouteAllowed("/positions", false), true);
  assert.equal(adminRouteAllowed("/administrator", false), true);
});
test("command menu hides admin pages from non-admins", () => {
  assert.ok(commandItems(false).every((p) => !p.path.startsWith("/admin")));
  assert.equal(commandItems(true).filter((p) => p.path.startsWith("/admin")).length, 14);
  assert.ok(commandItems(false).some((p) => p.path === "/settings"));
});
test("pageFor names the page a path belongs to", () => {
  assert.equal(pageFor("/")?.title, "Trade entry");
  assert.equal(pageFor("/orders")?.title, "Orders");
  assert.equal(pageFor("/settings")?.title, "Settings");
  assert.equal(pageFor("/admin/broker-connections")?.title, "Broker connections");
  assert.equal(pageFor("/admin/users/")?.title, "Users");
  assert.equal(pageFor("/nowhere"), null);
});
test("only_admins_see_the_compliance_nav_entry", () => {
  assert.ok(commandItems(true).some((p) => p.path === "/admin/compliance"));
  assert.ok(commandItems(false).every((p) => p.path !== "/admin/compliance"));
  assert.equal(adminRouteAllowed("/admin/compliance", false), false);
  assert.equal(adminTabFor("/admin/compliance")?.id, "setup");
});

test("approvals is listed only for approvers, inside Orders", () => {
  const orders = (c: boolean) => (sidebarFor(false, c).find((i) => i.id === "orders") as NavGroup).pages.map((p) => p.path);
  assert.deepEqual(orders(false), ["/orders"]);
  assert.deepEqual(orders(true), ["/orders", "/approvals"]);
  assert.ok(!commandItems(true).some((p) => p.path === "/approvals"));
  assert.ok(commandItems(false, true).some((p) => p.path === "/approvals"));
  assert.equal(pageFor("/approvals")?.title, "Approvals");
});
test("command menu lists every sidebar page", () => {
  const cmd = commandItems(false, true).map((p) => p.path);
  for (const p of flat(sidebarFor(true, true)).filter((p) => !p.path.startsWith("/admin"))) assert.ok(cmd.includes(p.path), p.path);
  assert.equal(new Set(cmd).size, cmd.length);
});
