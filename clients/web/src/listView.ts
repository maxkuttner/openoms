// A list in the browser: search, per-column filters, sort, paging and the
// remembered column/sort choices. components/ListView.tsx renders it; lists
// too big for the browser filter on the server instead (dataTable.ts).
import { isActive, type ColumnFilter, type SortDir, type TableState } from "./dataTable.ts";

export type Cell = string | number | boolean | null | undefined;

export type ListColumnSpec<T> = {
  id: string;
  label: string;
  /** What the column sorts, filters and searches by. */
  value: (row: T) => Cell;
  /** Sort by this instead (a status by severity, not alphabet). */
  sortValue?: (row: T) => Cell;
  filter?: "text" | "list" | "range";
  /** A list filter's choices; default: the values in the rows. */
  options?: string[];
  align?: "right";
  /** Hidden until the user picks it in Columns. */
  defaultHidden?: boolean;
  /** Not sortable (an icon column, say). */
  noSort?: boolean;
};

const text = (v: Cell): string => (v === null || v === undefined ? "" : String(v));

/** Whether one cell passes one column filter. */
export function matchesFilter(v: Cell, f: ColumnFilter): boolean {
  if (!isActive(f)) return true;
  if (f.kind === "text") return text(v).toLowerCase().includes(f.value.trim().toLowerCase());
  if (f.kind === "list") return f.values.includes(text(v));
  const n = typeof v === "number" ? v : Number(text(v));
  if (v === null || v === undefined || text(v) === "" || !Number.isFinite(n)) return false;
  const min = f.min.trim() === "" ? -Infinity : Number(f.min);
  const max = f.max.trim() === "" ? Infinity : Number(f.max);
  return n >= min && n <= max;
}

/** Numbers by value, text naturally ("a2" before "a10"); empty cells always last. */
export function compareCells(a: Cell, b: Cell, dir: SortDir = "asc"): number {
  const ea = a === null || a === undefined || a === "";
  const eb = b === null || b === undefined || b === "";
  if (ea || eb) return ea === eb ? 0 : ea ? 1 : -1;
  const sign = dir === "asc" ? 1 : -1;
  if (typeof a === "number" && typeof b === "number") return (a - b) * sign;
  if (typeof a === "boolean" && typeof b === "boolean") return (Number(a) - Number(b)) * sign;
  return text(a).localeCompare(text(b), undefined, { numeric: true, sensitivity: "base" }) * sign;
}

/** The rows that pass the search and every filter, in sort order. */
export function applyList<T>(
  rows: readonly T[],
  columns: readonly ListColumnSpec<T>[],
  state: Pick<TableState, "sort" | "dir" | "filters">,
  query = "",
  searchText?: (row: T) => string,
): T[] {
  const q = query.trim().toLowerCase();
  const byId = new Map(columns.map((c) => [c.id, c]));
  const filters = Object.entries(state.filters).filter(([id, f]) => byId.has(id) && isActive(f));
  const out = rows.filter((r) => {
    if (q && searchText && !searchText(r).toLowerCase().includes(q)) return false;
    return filters.every(([id, f]) => matchesFilter(byId.get(id)!.value(r), f));
  });
  const col = byId.get(state.sort);
  if (col && !col.noSort) {
    const by = col.sortValue ?? col.value;
    // Stable: equal rows keep the order they came in.
    return out.map((r, i) => [r, i] as const)
      .sort(([a, ia], [b, ib]) => compareCells(by(a), by(b), state.dir) || ia - ib)
      .map(([r]) => r);
  }
  return out;
}

/** A list filter's choices: the distinct non-empty values, sorted. */
export function facetValues<T>(rows: readonly T[], column: ListColumnSpec<T>): string[] {
  if (column.options) return column.options;
  const seen = new Set<string>();
  for (const r of rows) {
    const v = text(column.value(r));
    if (v !== "") seen.add(v);
  }
  return [...seen].sort((a, b) => a.localeCompare(b, undefined, { numeric: true }));
}

export const pageRows = <T,>(rows: readonly T[], s: Pick<TableState, "page" | "pageSize">): T[] =>
  rows.slice(s.page * s.pageSize, (s.page + 1) * s.pageSize);

/** "12 strategies" when nothing is filtered, "3 of 12" when something is. */
export function countLabel(shown: number, total: number, noun: { one: string; many: string }): string {
  if (shown === total) return `${total.toLocaleString("en-US")} ${total === 1 ? noun.one : noun.many}`;
  return `${shown.toLocaleString("en-US")} of ${total.toLocaleString("en-US")}`;
}

/** What a list remembers between visits: hidden columns and the sort. */
export type ListPrefs = { hidden?: string[]; sort?: string; dir?: SortDir };

type Store = Pick<Storage, "getItem" | "setItem">;
const storeKey = (id: string) => `oms-list:${id}`;
const defaultStore = (): Store | undefined => (typeof localStorage === "undefined" ? undefined : localStorage);

export function readPrefs(id: string, store: Store | undefined = defaultStore()): ListPrefs {
  try {
    const raw = store?.getItem(storeKey(id));
    if (!raw) return {};
    const p = JSON.parse(raw) as ListPrefs;
    return {
      hidden: Array.isArray(p.hidden) ? p.hidden.filter((h) => typeof h === "string") : undefined,
      sort: typeof p.sort === "string" ? p.sort : undefined,
      dir: p.dir === "asc" || p.dir === "desc" ? p.dir : undefined,
    };
  } catch {
    return {};
  }
}

export function writePrefs(id: string, prefs: ListPrefs, store: Store | undefined = defaultStore()): void {
  try {
    store?.setItem(storeKey(id), JSON.stringify(prefs));
  } catch {
    // Private mode or a full store: the list still works, it just forgets.
  }
}

/** A row as drawn: top level, or a child under its parent. */
export type Drawn<T> = { row: T; child: boolean; kids: number };

/**
 * Children go under their parent, which stays where the sort put it; a child
 * whose parent is not in `top` stays top level. Children come from `all`, so
 * a filter that hides a child keeps it with its listed parent. Only the
 * parents in `open` show their children.
 */
export function nestRows<T>(top: readonly T[], all: readonly T[], key: (r: T) => string, parent: (r: T) => string | null | undefined, open: ReadonlySet<string>): Drawn<T>[] {
  const listed = new Set(top.map(key));
  const kids = new Map<string, T[]>();
  for (const r of all) {
    const p = parent(r);
    if (p && listed.has(p)) kids.set(p, [...(kids.get(p) ?? []), r]);
  }
  const out: Drawn<T>[] = [];
  for (const r of top) {
    const p = parent(r);
    if (p && listed.has(p)) continue;
    const mine = kids.get(key(r)) ?? [];
    out.push({ row: r, child: false, kids: mine.length });
    if (open.has(key(r))) for (const c of mine) out.push({ row: c, child: true, kids: 0 });
  }
  return out;
}
