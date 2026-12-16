// State of a server-side data table: sort, per-column filters and paging,
// and how it becomes query parameters. The components in
// components/common/DataTable.tsx render it; the server does the work.

export type ColumnFilter =
  | { kind: "text"; value: string }
  | { kind: "list"; values: string[] }
  | { kind: "range"; min: string; max: string };

export type SortDir = "asc" | "desc";

export type TableState = {
  sort: string;
  dir: SortDir;
  filters: Record<string, ColumnFilter>;
  page: number;
  pageSize: number;
};

export const initialTable = (sort: string, pageSize = 50): TableState => ({ sort, dir: "asc", filters: {}, page: 0, pageSize });

/** Clicking a header: a new column sorts ascending, the same one flips. Back to page one either way. */
export function toggleSort(s: TableState, column: string): TableState {
  const dir: SortDir = s.sort === column && s.dir === "asc" ? "desc" : "asc";
  return { ...s, sort: column, dir, page: 0 };
}

/** Whether a filter narrows anything; an empty one is the same as none. */
export function isActive(f: ColumnFilter | undefined): boolean {
  if (!f) return false;
  if (f.kind === "text") return f.value.trim() !== "";
  if (f.kind === "list") return f.values.length > 0;
  return f.min.trim() !== "" || f.max.trim() !== "";
}

export function setFilter(s: TableState, column: string, f: ColumnFilter | undefined): TableState {
  const filters = { ...s.filters };
  if (f && isActive(f)) filters[column] = f;
  else delete filters[column];
  return { ...s, filters, page: 0 };
}

export const clearFilters = (s: TableState): TableState => ({ ...s, filters: {}, page: 0 });

/**
 * Query parameters for the state. A text or list filter goes out under the
 * column's name (`venue=XNYS,XNAS`); a range as `min_<column>`/`max_<column>`,
 * each scaled by `scale` (a percent column shown ×100 is stored ×1).
 */
export function toParams(s: TableState, extra: Record<string, string> = {}, scale: Record<string, number> = {}): URLSearchParams {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(extra)) if (v.trim() !== "") p.set(k, v.trim());
  for (const [col, f] of Object.entries(s.filters)) {
    if (!isActive(f)) continue;
    if (f.kind === "text") p.set(col, f.value.trim());
    else if (f.kind === "list") p.set(col, f.values.join(","));
    else {
      const k = scale[col] ?? 1;
      for (const [edge, raw] of [["min", f.min], ["max", f.max]] as const) {
        const n = Number(raw);
        if (raw.trim() !== "" && Number.isFinite(n)) p.set(`${edge}_${col}`, String(n * k));
      }
    }
  }
  p.set("sort", s.sort);
  p.set("dir", s.dir);
  p.set("limit", String(s.pageSize));
  p.set("offset", String(s.page * s.pageSize));
  return p;
}

/** "1–50 of 41,237"; "0 of 0" when nothing matches. */
export function rangeLabel(s: TableState, shown: number, total: number): string {
  if (total === 0 || shown === 0) return `0 of ${total.toLocaleString("en-US")}`;
  const from = s.page * s.pageSize + 1;
  return `${from.toLocaleString("en-US")}–${(from + shown - 1).toLocaleString("en-US")} of ${total.toLocaleString("en-US")}`;
}

export const lastPage = (s: TableState, total: number): number => Math.max(0, Math.ceil(total / s.pageSize) - 1);
