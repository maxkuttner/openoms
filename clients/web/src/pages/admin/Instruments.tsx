import { useState } from "react";
import { Search } from "lucide-react";
import { Link } from "react-router-dom";
import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebounced } from "@/lib/useDebounced";
import { api } from "../../api/client";
import type { InstrumentSummary } from "../../api/types";
import { Spinner } from "../../components/common";
import { Pill } from "../../components/status";
import { notify } from "../../components/notify";
import { ColumnHeader, ColumnsMenu, Pager, type ColumnDef } from "../../components/DataTable";
import { clearFilters, initialTable, toParams, type TableState } from "../../dataTable";

type CatalogPage = { rows: InstrumentSummary[]; total: number; facets: { venue: string[]; asset_class: string[]; status: string[] } };

// The whole catalog, every status: sorted, filtered and paged on the server
// (GET /admin/instruments/browse).
export function InstrumentsPage() {
  const [search, setSearch] = useState("");
  const debounced = useDebounced(search, 250);
  const [table, setTable] = useState<TableState>(() => initialTable("symbol"));
  const [hidden, setHidden] = useState<Set<string>>(new Set());
  const params = toParams(table, { search: debounced }, { dividend_yield: 0.01 }).toString();
  const { data, isLoading, isFetching, error } = useQuery<CatalogPage>({
    queryKey: ["/admin/instruments", "browse", params],
    queryFn: () => api.get<CatalogPage>(`/admin/instruments/browse?${params}`),
    placeholderData: keepPreviousData,
  });
  const columns: ColumnDef[] = [
    { id: "symbol", label: "Symbol", filter: { kind: "text" } },
    { id: "name", label: "Name", filter: { kind: "text" } },
    { id: "venue", label: "Venue", filter: { kind: "list", options: data?.facets.venue ?? [] } },
    { id: "asset_class", label: "Asset class", filter: { kind: "list", options: data?.facets.asset_class ?? [] } },
    { id: "status", label: "Status", filter: { kind: "list", options: data?.facets.status ?? [] } },
    { id: "dividend_yield", label: "Dividend yield", filter: { kind: "range", unit: "%" }, align: "right" },
  ];
  const visible = columns.filter((c) => !hidden.has(c.id));
  const rows = data?.rows ?? [];
  const filtered = Object.keys(table.filters).length > 0 || debounced.trim() !== "";
  const cell = (c: ColumnDef, i: InstrumentSummary) => {
    switch (c.id) {
      case "symbol": return <TableCell key={c.id}>{i.symbol}</TableCell>;
      case "name": return <TableCell key={c.id}>{i.name}</TableCell>;
      case "venue": return <TableCell key={c.id}>{i.venue}</TableCell>;
      case "asset_class": return <TableCell key={c.id}>{i.asset_class}</TableCell>;
      case "status": return <TableCell key={c.id}><Pill tone={i.status === "ACTIVE" ? "buy" : "muted"}>{i.status}</Pill></TableCell>;
      default: return <TableCell key={c.id} className="text-right"><DividendYield instrument={i} /></TableCell>;
    }
  };

  return (
    <div className="flex flex-col gap-3">
      <div className="flex items-center justify-between">
        <h2 className="text-base font-semibold">Instruments</h2>
        {(isLoading || isFetching) && <Spinner />}
      </div>
      <div role="toolbar" aria-label="instruments tools" className="flex flex-wrap items-center gap-2">
        <div className="relative w-64 max-w-full">
          <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input className="h-8 pl-8" aria-label="Search instruments" placeholder="Search symbol or name…" value={search} onChange={(e) => { setSearch(e.currentTarget.value); setTable((t) => ({ ...t, page: 0 })); }} />
        </div>
        {filtered && (
          <Button variant="ghost" size="sm" onClick={() => { setSearch(""); setTable(clearFilters); }}>Clear</Button>
        )}
        <span className="ml-auto text-xs text-muted-foreground num">{data ? `${data.total.toLocaleString("en-US")} instruments` : "Loading…"}</span>
        <ColumnsMenu columns={columns} hidden={hidden} onChange={setHidden} />
      </div>
      {error && <p className="text-sell">Failed to load instruments.</p>}
      <div className="rounded-md border">
        <Table>
          <TableHeader>
            <TableRow>
              {visible.map((c) => <ColumnHeader key={c.id} column={c} state={table} onChange={setTable} />)}
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((i) => <TableRow key={i.id}>{visible.map((c) => cell(c, i))}</TableRow>)}
            {!isLoading && rows.length === 0 && (
              <TableRow>
                <TableCell colSpan={visible.length} className="py-4 text-center text-muted-foreground">
                  {filtered ? "No instrument matches." : (
                    <>No instruments yet. Load a broker's universe from{" "}
                      <Link to="/admin/broker-connections" className="text-primary hover:underline">Broker connections</Link>.</>
                  )}
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </div>
      {data && <Pager state={table} shown={rows.length} total={data.total} onChange={setTable} />}
    </div>
  );
}

/** The yield the option model discounts the underlying by, edited in a popover. */
function DividendYield({ instrument }: { instrument: InstrumentSummary }) {
  const [open, setOpen] = useState(false);
  const [text, setText] = useState("");
  const client = useQueryClient();
  const save = useMutation({
    mutationFn: (pct: number) => api.put<void>(`/admin/instruments/${instrument.id}/dividend-yield`, { dividend_yield: pct / 100 }),
    onSuccess: () => {
      setOpen(false);
      client.invalidateQueries({ queryKey: ["/admin/instruments"] });
      notify({ color: "green", title: `${instrument.symbol} dividend yield saved`, message: "Option greeks on it use it from the next chain you open." });
    },
    onError: (e: Error) => notify({ color: "red", title: "Not saved", message: e.message }),
  });
  const pct = Number(text);
  const valid = text.trim() !== "" && Number.isFinite(pct) && pct >= 0 && pct < 100;
  return (
    <Popover open={open} onOpenChange={(o) => { setOpen(o); if (o) setText(String(+(instrument.dividend_yield * 100).toFixed(4))); }}>
      <PopoverTrigger asChild>
        <Button variant="ghost" size="xs" className="num">{(instrument.dividend_yield * 100).toFixed(2)}%</Button>
      </PopoverTrigger>
      <PopoverContent className="w-56" align="end">
        <form className="flex flex-col gap-2" onSubmit={(e) => { e.preventDefault(); if (valid) save.mutate(pct); }}>
          <label className="flex flex-col gap-1 text-xs">
            <span>{instrument.symbol} dividend yield, % a year</span>
            <Input className="h-8" inputMode="decimal" value={text} onChange={(e) => setText(e.currentTarget.value)} autoFocus />
          </label>
          <Button type="submit" size="sm" disabled={!valid || save.isPending}>{save.isPending ? "Saving…" : "Save"}</Button>
        </form>
      </PopoverContent>
    </Popover>
  );
}
