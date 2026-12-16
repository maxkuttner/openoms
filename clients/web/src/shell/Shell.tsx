import { useState } from "react";
import { NavLink, Outlet, useLocation } from "react-router-dom";
import { Activity, BriefcaseBusiness, CandlestickChart, ChevronRight, Clock, FileCheck, KeyRound, ListOrdered, Shield } from "lucide-react";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import {
  Sidebar, SidebarContent, SidebarFooter, SidebarGroup, SidebarHeader, SidebarInset, SidebarMenu, SidebarMenuButton,
  SidebarMenuItem, SidebarMenuSub, SidebarMenuSubButton, SidebarMenuSubItem, SidebarProvider, SidebarTrigger,
} from "@/components/ui/sidebar";
import { Separator } from "@/components/ui/separator";
import { authApi } from "../login/api";
import { goToLogin } from "../api/client";
import { Logo } from "../components/Logo";
import { JobsIndicator } from "../components/JobsIndicator";
import { adminTabFor, pageFor, sidebarFor, type NavGroup, type Page } from "../nav";
import { CommandMenu } from "./CommandMenu";
import { ConnectionDot } from "./ConnectionDot";
import { UserMenu } from "./UserMenu";
import { KillButton } from "../components/risk/KillButton";
import { RiskStatusButton } from "../components/risk/RiskStatus";
import { useSession } from "./session";

const PAGE_ICONS: Record<string, typeof Shield> = { jobs: Clock, events: Activity, api: KeyRound };
const GROUP_ICONS: Record<NavGroup["id"], typeof Shield> = {
  trade: CandlestickChart, portfolios: BriefcaseBusiness, orders: ListOrdered, "post-trade": FileCheck, admin: Shield,
};

/** Admin items stand for a whole Admin Panel tab; other items for their own path. */
function isActive(page: Page, pathname: string, group?: NavGroup["id"]): boolean {
  if (group === "admin") return adminTabFor(pathname)?.id === page.id;
  if (page.path === "/") return pathname === "/";
  return pathname === page.path || pathname.startsWith(page.path + "/");
}

/** A collapsible sidebar group; starts open for Trade or when it holds the current page. */
function Group({ group, pathname }: { group: NavGroup; pathname: string }) {
  const Icon = GROUP_ICONS[group.id];
  const holdsCurrent = group.pages.some((p) => isActive(p, pathname, group.id));
  return (
    <Collapsible asChild defaultOpen={group.id === "trade" || holdsCurrent} className="group/collapsible">
      <SidebarMenuItem>
        <CollapsibleTrigger asChild>
          <SidebarMenuButton className="font-medium text-sidebar-foreground" tooltip={group.title}>
            <Icon /> <span>{group.title}</span>
            <ChevronRight className="ml-auto transition-transform duration-200 group-data-[state=open]/collapsible:rotate-90" />
          </SidebarMenuButton>
        </CollapsibleTrigger>
        <CollapsibleContent>
          <SidebarMenuSub>
            {group.pages.map((p) => {
              const PageIcon = group.id === "admin" ? undefined : PAGE_ICONS[p.id];
              return (
              <SidebarMenuSubItem key={p.path}>
                <SidebarMenuSubButton asChild isActive={isActive(p, pathname, group.id)}>
                  <NavLink to={p.path} end={p.path === "/"}>{PageIcon && <PageIcon />}<span>{p.label ?? p.title}</span></NavLink>
                </SidebarMenuSubButton>
              </SidebarMenuSubItem>
              );
            })}
          </SidebarMenuSub>
        </CollapsibleContent>
      </SidebarMenuItem>
    </Collapsible>
  );
}

/** shadcn sidebar (groups, top-level links, Admin group for admins) + top bar + page. */
export function Shell() {
  const { admin, me } = useSession();
  const { pathname } = useLocation();
  const [cmdOpen, setCmdOpen] = useState(false);
  const nav = sidebarFor(admin, me.can_approve === true);
  const title = pathname.startsWith("/admin") ? "Admin Panel" : (pageFor(pathname)?.title ?? "");

  const signOut = () => {
    void authApi.logout().catch(() => undefined).then(() => goToLogin());
  };

  return (
    <SidebarProvider className="h-screen overflow-hidden">
      <Sidebar collapsible="offcanvas">
        <SidebarHeader className="flex-row items-center justify-between px-3 py-3">
          <Logo />
          <button
            type="button"
            onClick={() => setCmdOpen(true)}
            className="rounded border px-1 text-[10px] text-muted-foreground hover:text-foreground"
            aria-label="Open command menu"
          >
            ⌘K
          </button>
        </SidebarHeader>
        <SidebarContent>
          <SidebarGroup>
            <SidebarMenu>
              {nav.map((item) => {
                if ("pages" in item) return <Group key={item.id} group={item} pathname={pathname} />;
                const Icon = PAGE_ICONS[item.id];
                return (
                  <SidebarMenuItem key={item.path}>
                    <SidebarMenuButton asChild isActive={isActive(item, pathname)} tooltip={item.title}>
                      <NavLink to={item.path}>{Icon && <Icon />}<span>{item.title}</span></NavLink>
                    </SidebarMenuButton>
                  </SidebarMenuItem>
                );
              })}
            </SidebarMenu>
          </SidebarGroup>
        </SidebarContent>
        <SidebarFooter className="border-t">
          <UserMenu onSignOut={signOut} />
        </SidebarFooter>
      </Sidebar>
      <SidebarInset className="min-w-0">
        <header className="flex h-[38px] shrink-0 items-center gap-2 border-b px-2">
          <SidebarTrigger aria-label="Toggle sidebar" />
          <Separator orientation="vertical" className="h-4" />
          <span className="font-semibold">{title}</span>
          <div className="ml-auto flex items-center gap-3 pr-1.5">
            <RiskStatusButton />
            <KillButton />
            {admin && <JobsIndicator />}
            <ConnectionDot />
          </div>
        </header>
        <main className="min-h-0 flex-1 overflow-auto p-3.5">
          <Outlet />
        </main>
      </SidebarInset>
      <CommandMenu open={cmdOpen} setOpen={setCmdOpen} admin={admin} canApprove={me.can_approve === true} onSignOut={signOut} />
    </SidebarProvider>
  );
}
