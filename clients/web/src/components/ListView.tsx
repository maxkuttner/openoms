// The one list look (ERO-53): a toolbar with search, the row count, Columns
// and the page's primary action; sortable headers with per-column filters;
// one-line rows with their actions in a ⋯ menu; a pager past 50 rows. Sort
// and hidden columns are remembered per list. The rows are filtered here, in
// the browser; lists too big for that use the pieces in DataTable.tsx with
// dataTable.ts and let the server do it (Instruments, say).
import { useEffect, useMemo, useState, type ReactNode } from "react";
import { ChevronRight, MoreHorizontal, Search } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
  AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow, TableFooter } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { clearFilters, initialTable, isActive, type ColumnFilter, type TableState } from "../dataTable";
import { applyList, countLabel, facetValues, nestRows, pageRows, readPrefs, writePrefs, type ListColumnSpec } from "../listView";
import { ColumnHeader, ColumnsMenu, Pager, type ColumnDef } from "./DataTable";

export type ListColumn<T> = ListColumnSpec<T> & {
  /** How the cell looks; default: the value as text. */
  cell?: (row: T) => ReactNode;
  className?: string;
};

export type RowAction<T> = {
  label: string | ((row: T) => string);
  onSelect: (row: T) => unknown;
  /** Red, after a separator. */
  destructive?: boolean;
  /** Ask first: the pop-up's title and what will happen. */
  confirm?: { title: (row: T) => ReactNode; description?: (row: T) => ReactNode; confirmLabel?: string };
  /** Leave the item out for this row. */
  hidden?: (row: T) => boolean;
  disabled?: (row: T) => boolean;
};

export type ListViewProps<T> = {
  /** Where its sort and hidden columns are remembered. */
  id: string;
  rows: readonly T[] | undefined;
  columns: ListColumn<T>[];
  rowKey: (row: T) => string;
  noun: { one: string; many: string };
  /** The text the search box looks in; no search box without it. */
  search?: (row: T) => string;
  searchPlaceholder?: string;
  initialSort?: { id: string; dir?: "asc" | "desc" };
  /** Filters set when the list opens (Status = Active, say). */
  initialFilters?: Record<string, ColumnFilter>;
  actions?: RowAction<T>[];
  onRowClick?: (row: T) => void;
  /** Highlight a row (the one open in a side panel). */
  selected?: (row: T) => boolean;
  /** The primary action, right of Columns: a "New …" dialog trigger. */
  primary?: ReactNode;
  /** More toolbar controls after the search (a segmented filter, a date). */
  tools?: ReactNode;
  loading?: boolean;
  error?: unknown;
  /** What an empty list says; default "No {many} yet." */
  empty?: ReactNode;
  pageSize?: number;
  className?: string;
  /** Extra classes for a row (an inactive one greyed, say). */
  rowClassName?: (row: T) => string | undefined;
  /** A row's parent: children go under a listed parent, folded until opened. */
  parentKey?: (row: T) => string | null | undefined;
  /** A Total row kept at the bottom: a cell per column id, the first column's for a label. */
  footer?: Record<string, ReactNode>;
};

export function ListView<T>({
  id, rows, columns, rowKey, noun, search, searchPlaceholder, initialSort, initialFilters, actions, onRowClick, selected,
  primary, tools, loading, error, empty, pageSize = 50, className, rowClassName, parentKey, footer,
}: ListViewProps<T>) {
  const [table, setTable] = useState<TableState>(() => {
    const prefs = readPrefs(id);
    const sortOk = (s?: string) => !!s && columns.some((c) => c.id === s && !c.noSort);
    const sort = sortOk(prefs.sort) ? prefs.sort! : initialSort?.id ?? columns.find((c) => !c.noSort)?.id ?? "";
    const dir = sortOk(prefs.sort) ? prefs.dir ?? "asc" : initialSort?.dir ?? "asc";
    return { ...initialTable(sort, pageSize), dir, filters: initialFilters ?? {} };
  });
  const [hidden, setHidden] = useState<Set<string>>(() => {
    const prefs = readPrefs(id);
    return new Set(prefs.hidden ?? columns.filter((c) => c.defaultHidden).map((c) => c.id));
  });
  const [query, setQuery] = useState("");
  const [unfolded, setUnfolded] = useState<Set<string>>(new Set());
  const [asking, setAsking] = useState<{ action: RowAction<T>; row: T } | null>(null);

  useEffect(() => writePrefs(id, { hidden: [...hidden], sort: table.sort, dir: table.dir }), [id, hidden, table.sort, table.dir]);

  const all = rows ?? [];
  const shown = useMemo(() => applyList(all, columns, table, query, search), [all, columns, table, query, search]);
  const last = Math.max(0, Math.ceil(shown.length / table.pageSize) - 1);
  // A filter that shrinks the list mustn't leave us on a page past its end.
  const page = Math.min(table.page, last);
  const state = page === table.page ? table : { ...table, page };
  const pageTop = pageRows(shown, state);
  const visibleRows = pageTop;
  const drawn = parentKey
    ? nestRows(pageTop, all, rowKey, parentKey, unfolded)
    : pageTop.map((row) => ({ row, child: false, kids: 0 }));
  const fold = (k: string) => setUnfolded((s) => { const n = new Set(s); if (n.has(k)) n.delete(k); else n.add(k); return n; });

  const defs: ColumnDef[] = columns.map((c) => ({
    id: c.id,
    label: c.label,
    align: c.align,
    filter: c.filter === "list" ? { kind: "list", options: facetValues(all, c) } : c.filter ? { kind: c.filter } : undefined,
  }));
  const visible = columns.filter((c) => !hidden.has(c.id));
  const filtered = query.trim() !== "" || Object.values(table.filters).some(isActive);
  const hasActions = !!actions?.length;
  const span = visible.length + (hasActions ? 1 : 0);

  return (
    <div className={cn("flex flex-col gap-3", className)}>
      <div role="toolbar" aria-label={`${noun.many} tools`} className="flex flex-wrap items-center gap-2">
        {search && (
          <div className="relative w-64 max-w-full">
            <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              className="h-8 pl-8"
              aria-label={`Search ${noun.many}`}
              placeholder={searchPlaceholder ?? "Search…"}
              value={query}
              onChange={(e) => { setQuery(e.currentTarget.value); setTable((t) => ({ ...t, page: 0 })); }}
            />
          </div>
        )}
        {tools}
        {filtered && (
          <Button variant="ghost" size="sm" onClick={() => { setQuery(""); setTable(clearFilters); }}>Clear</Button>
        )}
        <span className="ml-auto text-xs text-muted-foreground num">{loading && !rows ? "Loading…" : countLabel(shown.length, all.length, noun)}</span>
        <ColumnsMenu columns={defs} hidden={hidden} onChange={setHidden} />
        {primary}
      </div>
      {error ? <p className="text-sm text-sell">Failed to load {noun.many}{error instanceof Error ? `: ${error.message}` : "."}</p> : null}
      <div className="rounded-md border">
        <Table>
          <TableHeader>
            <TableRow>
              {visible.map((c) => {
                const def = defs.find((d) => d.id === c.id)!;
                return c.noSort
                  ? <TableHead key={c.id} className={c.align === "right" ? "text-right" : undefined}>{c.label}</TableHead>
                  : <ColumnHeader key={c.id} column={def} state={state} onChange={setTable} />;
              })}
              {hasActions && <TableHead className="w-10"><span className="sr-only">Actions</span></TableHead>}
            </TableRow>
          </TableHeader>
          <TableBody>
            {loading && !rows && [0, 1, 2].map((i) => (
              <TableRow key={i}>
                {Array.from({ length: span }, (_, j) => <TableCell key={j}><Skeleton className="h-3 w-3/4" /></TableCell>)}
              </TableRow>
            ))}
            {drawn.map(({ row: r, child, kids }) => (
              <TableRow
                key={rowKey(r)}
                data-state={selected?.(r) ? "selected" : undefined}
                className={cn(onRowClick && "cursor-pointer", child && "bg-muted/30", rowClassName?.(r))}
                onClick={onRowClick ? (e) => {
                  // Clicks on a control inside the row are the control's.
                  if ((e.target as HTMLElement).closest("button,a,input,label,[role=menuitem]")) return;
                  onRowClick(r);
                } : undefined}
              >
                {visible.map((c, i) => (
                  <TableCell key={c.id} className={cn("whitespace-nowrap", c.align === "right" && "text-right num", c.className, i === 0 && child && "pl-8")}>
                    {i === 0 && parentKey && kids > 0 && (
                      <Button
                        variant="ghost" size="icon-xs" className="-ml-1 mr-1"
                        aria-expanded={unfolded.has(rowKey(r))}
                        aria-label={unfolded.has(rowKey(r)) ? `Hide ${kids} child rows` : `Show ${kids} child rows`}
                        onClick={() => fold(rowKey(r))}
                      >
                        <ChevronRight className={cn("transition-transform", unfolded.has(rowKey(r)) && "rotate-90")} />
                      </Button>
                    )}
                    {c.cell ? c.cell(r) : String(c.value(r) ?? "")}
                  </TableCell>
                ))}
                {hasActions && (
                  <TableCell className="w-10 py-0 text-right">
                    <RowMenu row={r} actions={actions!} onAsk={(action) => setAsking({ action, row: r })} />
                  </TableCell>
                )}
              </TableRow>
            ))}
            {!(loading && !rows) && visibleRows.length === 0 && (
              <TableRow>
                <TableCell colSpan={span} className="py-6 text-center text-muted-foreground">
                  {all.length === 0 ? (empty ?? `No ${noun.many} yet.`) : (
                    <span className="inline-flex items-center gap-2">
                      No {noun.one} matches.
                      <Button variant="outline" size="xs" onClick={() => { setQuery(""); setTable(clearFilters); }}>Clear search and filters</Button>
                    </span>
                  )}
                </TableCell>
              </TableRow>
            )}
          </TableBody>
          {footer && visibleRows.length > 0 && (
            <TableFooter className="sticky bottom-0 bg-muted">
              <TableRow className="hover:bg-transparent">
                {visible.map((c) => (
                  <TableCell key={c.id} className={cn("whitespace-nowrap font-semibold", c.align === "right" && "text-right num")}>
                    {footer[c.id]}
                  </TableCell>
                ))}
                {hasActions && <TableCell className="w-10" />}
              </TableRow>
            </TableFooter>
          )}
        </Table>
      </div>
      {shown.length > table.pageSize && <Pager state={state} shown={visibleRows.length} total={shown.length} onChange={setTable} />}
      <AlertDialog open={!!asking} onOpenChange={(o) => { if (!o) setAsking(null); }}>
        {asking?.action.confirm && (
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>{asking.action.confirm.title(asking.row)}</AlertDialogTitle>
              {asking.action.confirm.description && <AlertDialogDescription>{asking.action.confirm.description(asking.row)}</AlertDialogDescription>}
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>Cancel</AlertDialogCancel>
              <AlertDialogAction
                variant={asking.action.destructive ? "destructive" : "default"}
                onClick={() => void asking.action.onSelect(asking.row)}
              >
                {asking.action.confirm.confirmLabel ?? labelOf(asking.action, asking.row)}
              </AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        )}
      </AlertDialog>
    </div>
  );
}

const labelOf = <T,>(a: RowAction<T>, r: T) => (typeof a.label === "function" ? a.label(r) : a.label);

function RowMenu<T>({ row, actions, onAsk }: { row: T; actions: RowAction<T>[]; onAsk: (a: RowAction<T>) => void }) {
  const items = actions.filter((a) => !a.hidden?.(row));
  if (items.length === 0) return null;
  const plain = items.filter((a) => !a.destructive);
  const red = items.filter((a) => a.destructive);
  const item = (a: RowAction<T>) => (
    <DropdownMenuItem
      key={labelOf(a, row)}
      variant={a.destructive ? "destructive" : "default"}
      disabled={a.disabled?.(row)}
      onSelect={() => (a.confirm ? onAsk(a) : void a.onSelect(row))}
    >
      {labelOf(a, row)}{a.confirm ? "…" : ""}
    </DropdownMenuItem>
  );
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="icon-xs" aria-label="Row actions"><MoreHorizontal /></Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end">
        {plain.map(item)}
        {plain.length > 0 && red.length > 0 && <DropdownMenuSeparator />}
        {red.map(item)}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
