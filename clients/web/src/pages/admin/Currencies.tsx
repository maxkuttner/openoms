import { useEffect, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Plus } from "lucide-react";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { api } from "../../api/client";
import { ListView, type ListColumn, type RowAction } from "../../components/ListView";
import { Pill } from "../../components/status";
import { type Currency, type CurrencyDraft, draftBody, draftError, draftOf, emptyDraft } from "../../currencies";

const KEY = ["/admin/currencies"];

// The currencies instruments can be priced in. A pair whose quote currency is
// missing is skipped at instrument-universe load ("unknown currency X"): add it
// here, then load the universe again. No delete: instruments reference them.
export function CurrenciesPage() {
  const qc = useQueryClient();
  const [params, setParams] = useSearchParams();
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

  const edit = (c: Currency) => setEditing({ draft: draftOf(c), isNew: false });
  const columns: ListColumn<Currency>[] = [
    { id: "code", label: "Code", value: (c) => c.code, filter: "text" },
    { id: "name", label: "Name", value: (c) => c.name, filter: "text" },
    { id: "numeric", label: "Numeric", value: (c) => c.numeric_code, filter: "text", cell: (c) => c.numeric_code ?? "—" },
    { id: "decimals", label: "Decimals", value: (c) => c.minor_units, filter: "range", align: "right", cell: (c) => c.minor_units ?? "—" },
    {
      id: "status", label: "Status", value: (c) => (c.is_active ? "Active" : "Inactive"), filter: "list",
      cell: (c) => <Pill tone={c.is_active ? "buy" : "muted"}>{c.is_active ? "Active" : "Inactive"}</Pill>,
    },
  ];
  const actions: RowAction<Currency>[] = [
    { label: "Edit", onSelect: edit },
    { label: (c) => (c.is_active ? "Deactivate" : "Activate"), disabled: () => toggle.isPending, onSelect: (c) => toggle.mutate(c) },
  ];

  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-base font-semibold">Currencies</h2>
      {toggle.error && <p className="text-sell">{(toggle.error as Error).message}</p>}
      <ListView
        rowClassName={(c) => (c.is_active ? undefined : "text-muted-foreground")}
        id="admin-currencies"
        rows={data}
        columns={columns}
        rowKey={(c) => c.code}
        noun={{ one: "currency", many: "currencies" }}
        search={(c) => `${c.code} ${c.name}`}
        searchPlaceholder="Search code or name…"
        initialSort={{ id: "code" }}
        actions={actions}
        onRowClick={edit}
        primary={<Button size="sm" onClick={() => setEditing({ draft: emptyDraft(), isNew: true })}><Plus />Add currency</Button>}
        loading={isLoading}
        error={error}
      />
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
      <DialogContent aria-describedby={undefined}>
        <DialogHeader>
          <DialogTitle>{isNew ? "Add currency" : `Edit ${d.code}`}</DialogTitle>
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
