// The app's navigation in one table: the sidebar (Trade group, main pages,
// and the Admin group for admins), the account pages behind the user menu,
// and the Admin Panel's tabs. Sidebar, command menu and titles read it.
// Paths are relative to the router base (/app/ in production).

export type Page = { id: string; title: string; path: string };
export type AdminTab = { id: "people" | "setup" | "connectivity" | "monitoring" | "security"; title: string; pages: Page[] };

export type NavGroup = { id: "trade" | "admin"; title: string; pages: Page[] };

export const TRADE_GROUP: NavGroup = {
  id: "trade",
  title: "Trade",
  pages: [
    { id: "trade", title: "Trade entry", path: "/" },
    { id: "strategies", title: "Strategies", path: "/strategies" },
    { id: "api", title: "API", path: "/api" },
  ],
};

export const MAIN_PAGES: Page[] = [
  { id: "portfolios", title: "Portfolios", path: "/portfolios" },
  { id: "orders", title: "Orders", path: "/orders" },
  { id: "allocations", title: "Allocations", path: "/allocations" },
  { id: "tca", title: "Execution quality", path: "/tca" },
  { id: "statements", title: "Statements", path: "/statements" },
  { id: "jobs", title: "Jobs", path: "/jobs" },
  { id: "events", title: "Events", path: "/events" },
];

/** Listed only for principals who may approve somewhere. */
export const APPROVALS_PAGE: Page = { id: "approvals", title: "Approvals", path: "/approvals" };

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
      admin("api", "API"),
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

export function mainPages(canApprove: boolean): Page[] {
  if (!canApprove) return MAIN_PAGES;
  const i = MAIN_PAGES.findIndex((p) => p.id === "orders") + 1;
  return [...MAIN_PAGES.slice(0, i), APPROVALS_PAGE, ...MAIN_PAGES.slice(i)];
}

export function sidebarFor(isAdmin: boolean, canApprove = false): { groups: NavGroup[]; pages: Page[] } {
  return { groups: isAdmin ? [TRADE_GROUP, ADMIN_GROUP] : [TRADE_GROUP], pages: mainPages(canApprove) };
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
  const pages = [...TRADE_GROUP.pages, ...mainPages(canApprove), ...ACCOUNT_PAGES];
  return isAdmin ? [...pages, ...ADMIN_TABS.flatMap((t) => t.pages)] : pages;
}

/** The page a router path belongs to (for the top bar title), or null. */
export function pageFor(path: string): Page | null {
  const p = path.length > 1 ? path.replace(/\/+$/, "") : path;
  const all = [...TRADE_GROUP.pages, ...MAIN_PAGES, APPROVALS_PAGE, ...ACCOUNT_PAGES, ...ADMIN_TABS.flatMap((t) => t.pages)];
  return all.find((pg) => pg.path === p) ?? all.find((pg) => pg.path !== "/" && p.startsWith(pg.path + "/")) ?? null;
}
