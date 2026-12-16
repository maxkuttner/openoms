// The app's navigation in one table: the sidebar (groups, top-level links,
// and the Admin group for admins), the account pages behind the user menu,
// and the Admin Panel's tabs. Sidebar, command menu and titles read it.
// Paths are relative to the router base (/app/ in production).

export type Page = { id: string; title: string; path: string; label?: string };
export type AdminTab = { id: "people" | "setup" | "connectivity" | "monitoring" | "security"; title: string; pages: Page[] };

export type NavGroup = { id: "trade" | "portfolios" | "orders" | "post-trade" | "admin"; title: string; pages: Page[] };

// "label" is the shorter name in the sidebar; the page title and command menu use "title".

export const TRADE_GROUP: NavGroup = {
  id: "trade",
  title: "Trade",
  pages: [
    { id: "trade", title: "Trade entry", path: "/" },
    { id: "strategies", title: "Strategies", path: "/strategies" },
    { id: "api", title: "API Keys", path: "/api" },
  ],
};

export const PORTFOLIOS_GROUP: NavGroup = {
  id: "portfolios",
  title: "Portfolios",
  pages: [
    { id: "portfolios", title: "Portfolios", label: "All portfolios", path: "/portfolios" },
    { id: "allocations", title: "Allocations", path: "/allocations" },
  ],
};

export const ORDERS_GROUP: NavGroup = {
  id: "orders",
  title: "Orders",
  pages: [{ id: "orders", title: "Orders", label: "History", path: "/orders" }],
};

/** Listed only for principals who may approve somewhere. */
export const APPROVALS_PAGE: Page = { id: "approvals", title: "Approvals", path: "/approvals" };

export const POST_TRADE_GROUP: NavGroup = {
  id: "post-trade",
  title: "Post-trade",
  pages: [
    { id: "statements", title: "Statements", path: "/statements" },
    { id: "tca", title: "Execution quality", path: "/tca" },
  ],
};

/** Links shown below the groups, before Admin. */
export const TOP_PAGES: Page[] = [
  { id: "jobs", title: "Jobs", path: "/jobs" },
  { id: "events", title: "Events", path: "/events" },
];

export const ACCOUNT_PAGES: Page[] = [
  { id: "settings", title: "Settings", path: "/settings" },
];

const admin = (id: string, title: string): Page => ({ id, title, path: `/admin/${id}` });

export const ADMIN_TABS: AdminTab[] = [
  { id: "people", title: "Organisation", pages: [admin("users", "Users"), admin("groups", "Groups")] },
  {
    id: "setup",
    title: "Trading",
    pages: [
      admin("portfolios", "Portfolios"),
      admin("strategies", "Strategies"),
      admin("risk-limits", "Risk limits"),
      admin("compliance", "Compliance"),
      admin("instruments", "Instruments"),
      admin("currencies", "Currencies"),
      admin("api", "API Keys"),
    ],
  },
  { id: "connectivity", title: "Connectivity", pages: [admin("broker-connections", "Broker connections"), admin("data-feeds", "Data feeds"), admin("drop-copy", "Drop copy")] },
  { id: "monitoring", title: "Reconciliation", pages: [admin("breaks", "Breaks")] },
  { id: "security", title: "Security", pages: [admin("sign-in", "Sign-in")] },
];

/** One sidebar entry per Admin Panel tab, opening the tab's first page. */
export const ADMIN_GROUP: NavGroup = {
  id: "admin",
  title: "Admin",
  pages: ADMIN_TABS.map((t) => ({ id: t.id, title: t.title, path: t.pages[0].path })),
};

/** The Orders group; it holds Approvals only when the user may approve. */
export function ordersGroup(canApprove: boolean): NavGroup {
  return canApprove ? { ...ORDERS_GROUP, pages: [...ORDERS_GROUP.pages, APPROVALS_PAGE] } : ORDERS_GROUP;
}

export type NavItem = NavGroup | Page;

/** The sidebar in render order: groups and top-level links. */
export function sidebarFor(isAdmin: boolean, canApprove = false): NavItem[] {
  const items: NavItem[] = [TRADE_GROUP, PORTFOLIOS_GROUP, ordersGroup(canApprove), POST_TRADE_GROUP, ...TOP_PAGES];
  return isAdmin ? [...items, ADMIN_GROUP] : items;
}

const LEGACY: Record<string, string> = { "/positions": "/portfolios", "/reported": "/strategies", "/admin/blotter": "/orders" };

/** Where a pre-redesign path now lives, or null. */
export function legacyRedirect(path: string): string | null {
  return LEGACY[path.replace(/\/+$/, "")] ?? null;
}

const isAdminPath = (path: string) => path === "/admin" || path.startsWith("/admin/");

export function adminTabFor(path: string): AdminTab | null {
  const p = path.replace(/\/+$/, "");
  return ADMIN_TABS.find((t) => t.pages.some((pg) => p === pg.path || p.startsWith(pg.path + "/"))) ?? null;
}

export function adminRouteAllowed(path: string, isAdmin: boolean): boolean {
  return isAdmin || !isAdminPath(path);
}

export function commandItems(isAdmin: boolean, canApprove = false): Page[] {
  const sidebar = sidebarFor(false, canApprove).flatMap((i) => ("pages" in i ? i.pages : [i]));
  const pages = [...sidebar, ...ACCOUNT_PAGES];
  return isAdmin ? [...pages, ...ADMIN_TABS.flatMap((t) => t.pages)] : pages;
}

/** The page a router path belongs to (for the top bar title), or null. */
export function pageFor(path: string): Page | null {
  const p = path.length > 1 ? path.replace(/\/+$/, "") : path;
  const all = [...sidebarFor(false, true).flatMap((i) => ("pages" in i ? i.pages : [i])), ...ACCOUNT_PAGES, ...ADMIN_TABS.flatMap((t) => t.pages)];
  return all.find((pg) => pg.path === p) ?? all.find((pg) => pg.path !== "/" && p.startsWith(pg.path + "/")) ?? null;
}
