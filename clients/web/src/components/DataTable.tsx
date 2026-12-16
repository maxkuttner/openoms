// Shared pieces of a server-side data table: a sortable, filterable column
// header, a show/hide-columns menu and a pager. State and query parameters
// live in dataTable.ts.
import { useEffect, useState } from "react";
import { ArrowDown, ArrowUp, ArrowUpDown, ChevronLeft, ChevronRight, Columns3, ListFilter } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { DropdownMenu, DropdownMenuCheckboxItem, DropdownMenuContent, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { TableHead } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { isActive, lastPage, rangeLabel, setFilter, toggleSort, type ColumnFilter, type TableState } from "../dataTable";

export type FilterSpec =
  | { kind: "text" }
  | { kind: "list"; options: string[] }
  | { kind: "range"; unit?: string };

export type ColumnDef = { id: string; label: string; filter?: FilterSpec; align?: "right" };

/** A column header: click the name to sort; the funnel opens its filter. */
export function ColumnHeader({ column, state, onChange }: { column: ColumnDef; state: TableState; onChange: (s: TableState) => void }) {
  const sorted = state.sort === column.id ? state.dir : null;
  const SortIcon = sorted === "asc" ? ArrowUp : sorted === "desc" ? ArrowDown : ArrowUpDown;
  const filtered = isActive(state.filters[column.id]);
  return (
    <TableHead aria-sort={sorted === "asc" ? "ascending" : sorted === "desc" ? "descending" : "none"} className={column.align === "right" ? "text-right" : undefined}>
      <div className={cn("flex items-center gap-0.5", column.align === "right" && "justify-end")}>
        <Button variant="ghost" size="xs" className="-ml-2 font-medium" onClick={() => onChange(toggleSort(state, column.id))}>
          {column.label}
          <SortIcon className={sorted ? "text-foreground" : "text-muted-foreground/50"} />
        </Button>
        {column.filter && (
          <FilterPopover
            column={column}
            spec={column.filter}
            value={state.filters[column.id]}
            active={filtered}
            onChange={(f) => onChange(setFilter(state, column.id, f))}
          />
        )}
      </div>
    </TableHead>
  );
}

function FilterPopover({ column, spec, value, active, onChange }: {
  column: ColumnDef; spec: FilterSpec; value: ColumnFilter | undefined; active: boolean; onChange: (f: ColumnFilter | undefined) => void;
}) {
  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button variant={active ? "secondary" : "ghost"} size="icon-xs" aria-label={`Filter ${column.label}`}>
          <ListFilter className={active ? "text-primary" : "text-muted-foreground/60"} />
        </Button>
      </PopoverTrigger>
      <PopoverContent className="w-60 p-3" align="start">
        <div className="flex flex-col gap-2 text-xs">
          <span className="font-medium">{column.label}</span>
          {spec.kind === "text" && <TextFilter value={value?.kind === "text" ? value.value : ""} onChange={(v) => onChange({ kind: "text", value: v })} />}
          {spec.kind === "list" && (
            <ListFilterBody options={spec.options} values={value?.kind === "list" ? value.values : []} onChange={(values) => onChange({ kind: "list", values })} />
          )}
          {spec.kind === "range" && (
            <RangeFilter unit={spec.unit} value={value?.kind === "range" ? value : { kind: "range", min: "", max: "" }} onChange={onChange} />
          )}
          {active && (
            <Button variant="ghost" size="xs" className="self-start" onClick={() => onChange(undefined)}>Clear</Button>
          )}
        </div>
      </PopoverContent>
    </Popover>
  );
}

/** Typed text applies after a short pause, not on every key. */
function TextFilter({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  const [text, setText] = useState(value);
  useEffect(() => setText(value), [value]);
  useEffect(() => {
    if (text === value) return;
    const t = setTimeout(() => onChange(text), 300);
    return () => clearTimeout(t);
  }, [text, value, onChange]);
  return <Input className="h-7" placeholder="Contains…" value={text} onChange={(e) => setText(e.currentTarget.value)} autoFocus />;
}

function ListFilterBody({ options, values, onChange }: { options: string[]; values: string[]; onChange: (v: string[]) => void }) {
  if (options.length === 0) return <span className="text-muted-foreground">No values.</span>;
  return (
    <div className="flex max-h-60 flex-col gap-1.5 overflow-y-auto">
      {options.map((o) => (
        <Label key={o} className="flex items-center gap-2 text-xs font-normal">
          <Checkbox
            checked={values.includes(o)}
            onCheckedChange={(c) => onChange(c === true ? [...values, o] : values.filter((v) => v !== o))}
          />
          {o}
        </Label>
      ))}
    </div>
  );
}

function RangeFilter({ unit, value, onChange }: { unit?: string; value: Extract<ColumnFilter, { kind: "range" }>; onChange: (f: ColumnFilter) => void }) {
  const [min, setMin] = useState(value.min);
  const [max, setMax] = useState(value.max);
  useEffect(() => { setMin(value.min); setMax(value.max); }, [value.min, value.max]);
  return (
    <form className="flex items-center gap-1.5" onSubmit={(e) => { e.preventDefault(); onChange({ kind: "range", min, max }); }}>
      <Input className="h-7" inputMode="decimal" placeholder="Min" value={min} onChange={(e) => setMin(e.currentTarget.value)} autoFocus />
      <span>–</span>
      <Input className="h-7" inputMode="decimal" placeholder="Max" value={max} onChange={(e) => setMax(e.currentTarget.value)} />
      {unit && <span className="text-muted-foreground">{unit}</span>}
      <Button type="submit" size="xs">Apply</Button>
    </form>
  );
}

/** Show or hide columns. */
export function ColumnsMenu({ columns, hidden, onChange }: { columns: ColumnDef[]; hidden: Set<string>; onChange: (h: Set<string>) => void }) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="outline" size="sm"><Columns3 />Columns</Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end">
        {columns.map((c) => (
          <DropdownMenuCheckboxItem
            key={c.id}
            checked={!hidden.has(c.id)}
            // Keep at least one column visible.
            disabled={!hidden.has(c.id) && hidden.size >= columns.length - 1}
            onSelect={(e) => e.preventDefault()}
            onCheckedChange={(on) => {
              const next = new Set(hidden);
              if (on) next.delete(c.id);
              else next.add(c.id);
              onChange(next);
            }}
          >
            {c.label}
          </DropdownMenuCheckboxItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** "1–50 of 41,237" with previous/next. */
export function Pager({ state, shown, total, onChange }: { state: TableState; shown: number; total: number; onChange: (s: TableState) => void }) {
  const last = lastPage(state, total);
  return (
    <div className="flex items-center justify-end gap-2 text-xs">
      <span className="num text-muted-foreground">{rangeLabel(state, shown, total)}</span>
      <Button variant="outline" size="icon-xs" aria-label="Previous page" disabled={state.page === 0} onClick={() => onChange({ ...state, page: state.page - 1 })}>
        <ChevronLeft />
      </Button>
      <Button variant="outline" size="icon-xs" aria-label="Next page" disabled={state.page >= last} onClick={() => onChange({ ...state, page: state.page + 1 })}>
        <ChevronRight />
      </Button>
    </div>
  );
}
