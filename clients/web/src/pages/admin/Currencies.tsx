import { useEffect, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { api } from "../../api/client";
import { Spinner } from "../../components/common";
import { type Currency, type CurrencyDraft, draftBody, draftError, draftOf, emptyDraft } from "../../currencies";

const KEY = ["/admin/currencies"];

// The currencies instruments can be priced in. A pair whose quote currency is
// missing is skipped at instrument-universe load ("unknown currency X"): add it
// here, then load the universe again. No delete: instruments reference them.
export function CurrenciesPage() {
  const qc = useQueryClient();
  const [params, setParams] = useSearchParams();
  const [search, setSearch] = useState("");
  const [editing, setEditing] = useState<{ draft: CurrencyDraft; isNew: boolean } | null>(null);
  const { data, isLoading, error } = useQuery<Currency[]>({ queryKey: KEY, queryFn: () => api.get<Currency[]>("/admin/currencies") });

  // /admin/currencies?add=XRP (from a universe load report) opens the add dialog prefilled.
  const add = params.get("add");
  useEffect(() => {
    if (add) {
      setEditing({ draft: emptyDraft(add), isNew: true });
      setParams({}, { replace: true });
    }
  }, [add, setParams]);

  const toggle = useMutation({
    mutationFn: (c: Currency) => api.put<Currency>(`/admin/currencies/${encodeURIComponent(c.code)}`, { ...draftBody(draftOf(c)), is_active: !c.is_active }),
    onSuccess: () => qc.invalidateQueries({ queryKey: KEY }),
  });

  const q = search.trim().toLowerCase();
  const rows = (data ?? []).filter((c) => !q || c.code.toLowerCase().includes(q) || c.name.toLowerCase().includes(q));

  return (
    <div className="flex flex-col gap-3">
      <div className="flex items-center justify-between">
        <h2 className="text-sm font-semibold">Currencies</h2>
        <div className="flex items-center gap-2">
          {isLoading && <Spinner />}
          <Button size="sm" onClick={() => setEditing({ draft: emptyDraft(), isNew: true })}>Add currency</Button>
        </div>
      </div>
      <p className="text-muted-foreground">
        The currencies instruments can be priced in. A pair whose quote currency is missing is skipped when a broker's
        instrument universe is loaded: add the currency here, then load the universe again.
      </p>
      <Input className="h-8 max-w-sm" placeholder="Search code or name…" value={search} onChange={(e) => setSearch(e.currentTarget.value)} />
      {error && <p className="text-sell">Failed to load currencies.</p>}
      {toggle.error && <p className="text-sell">{(toggle.error as Error).message}</p>}
      <div className="rounded-md border">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Code</TableHead>
              <TableHead>Name</TableHead>
              <TableHead>Numeric</TableHead>
              <TableHead className="text-right">Decimals</TableHead>
              <TableHead>Active</TableHead>
              <TableHead />
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((c) => (
              <TableRow key={c.code} className={c.is_active ? "" : "text-muted-foreground"}>
                <TableCell className="font-semibold">{c.code}</TableCell>
                <TableCell>{c.name}</TableCell>
                <TableCell className="num">{c.numeric_code ?? "—"}</TableCell>
                <TableCell className="num text-right">{c.minor_units ?? "—"}</TableCell>
                <TableCell>
                  <Switch
                    checked={c.is_active}
                    disabled={toggle.isPending}
                    onCheckedChange={() => toggle.mutate(c)}
                    aria-label={`${c.code} active`}
                  />
                </TableCell>
                <TableCell className="text-right">
                  <Button size="sm" variant="ghost" onClick={() => setEditing({ draft: draftOf(c), isNew: false })}>Edit</Button>
                </TableCell>
              </TableRow>
            ))}
            {!isLoading && rows.length === 0 && (
              <TableRow>
                <TableCell colSpan={6} className="py-4 text-center text-muted-foreground">No currencies match.</TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </div>
      {editing && (
        <CurrencyDialog
          initial={editing.draft}
          isNew={editing.isNew}
          active={(data ?? []).find((c) => c.code === editing.draft.code)?.is_active ?? true}
          onClose={() => setEditing(null)}
        />
      )}
    </div>
  );
}

function CurrencyDialog({ initial, isNew, active, onClose }: { initial: CurrencyDraft; isNew: boolean; active: boolean; onClose: () => void }) {
  const qc = useQueryClient();
  const [d, setD] = useState(initial);
  const problem = draftError(d);
  const save = useMutation({
    mutationFn: () =>
      isNew
        ? api.post<Currency>("/admin/currencies", draftBody(d))
        : api.put<Currency>(`/admin/currencies/${encodeURIComponent(d.code)}`, { ...draftBody(d), is_active: active }),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: KEY });
      onClose();
    },
  });
  const set = (k: keyof CurrencyDraft) => (e: React.ChangeEvent<HTMLInputElement>) => setD({ ...d, [k]: e.currentTarget.value });

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{isNew ? "Add currency" : `Edit ${d.code}`}</DialogTitle>
          <DialogDescription>
            ISO 4217 currencies have a 3-digit numeric code; crypto assets have none and usually 8 decimals.
          </DialogDescription>
        </DialogHeader>
        <form
          className="grid gap-3"
          onSubmit={(e) => {
            e.preventDefault();
            if (!problem) save.mutate();
          }}
        >
          <div className="grid gap-1.5">
            <Label htmlFor="cur-code">Code</Label>
            <Input id="cur-code" value={d.code} disabled={!isNew} onChange={set("code")} placeholder="e.g. XRP" autoFocus={isNew} />
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor="cur-name">Name</Label>
            <Input id="cur-name" value={d.name} onChange={set("name")} placeholder="e.g. XRP" autoFocus={!isNew} />
          </div>
          <div className="grid grid-cols-2 gap-3">
            <div className="grid gap-1.5">
              <Label htmlFor="cur-num">Numeric code</Label>
              <Input id="cur-num" value={d.numeric} onChange={set("numeric")} placeholder="none" inputMode="numeric" />
            </div>
            <div className="grid gap-1.5">
              <Label htmlFor="cur-dec">Decimals</Label>
              <Input id="cur-dec" value={d.decimals} onChange={set("decimals")} placeholder="e.g. 2" inputMode="numeric" />
            </div>
          </div>
          {(problem || save.error) && <p className="text-sell text-xs">{problem ?? (save.error as Error).message}</p>}
          <DialogFooter>
            <Button type="button" variant="ghost" onClick={onClose}>Cancel</Button>
            <Button type="submit" disabled={!!problem || save.isPending}>{isNew ? "Add" : "Save"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
