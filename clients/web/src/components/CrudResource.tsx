import { useState, type ReactNode } from "react";
import { Plus } from "lucide-react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { NumberInput, Select, TextField } from "./form";
import { ListView, type ListColumn, type RowAction } from "./ListView";
import { Pill } from "./status";
import { api } from "../api/client";
import { notifyError, notifyOk, useList, useApiMutation } from "../api/hooks";
import { InstrumentSelect } from "./InstrumentSelect";
import { INACTIVE, isActive, type Resource } from "../lifecycle";
import type { Cell } from "../listView";
import { changedOnly, initialFormValues } from "../crud";

export type Field = {
  name: string;
  label: string;
  type?: "text" | "number" | "select" | "checkbox" | "instrument";
  // Fixed options, or options that depend on the other fields' values.
  options?: Option[] | ((values: Record<string, any>) => Option[]);
  // A line under the input; may depend on the other fields' values.
  description?: (values: Record<string, any>) => ReactNode;
  // Populate a select from another list endpoint, mapping each row to {value,label}.
  optionsPath?: string;
  optionValue?: string;
  optionLabel?: string;
  optionFilter?: (row: any) => boolean; // keep only some rows of optionsPath
  required?: boolean;
  default?: string; // starting value for a new row
  inCreate?: boolean; // default true
  inEdit?: boolean; // default true
};

type Option = { value: string; label: string };

export type Column = {
  key: string;
  label: string;
  render?: (row: any) => ReactNode;
  /** What it sorts and filters by; default row[key]. */
  value?: (row: any) => Cell;
  filter?: "text" | "list" | "range";
  align?: "right";
  defaultHidden?: boolean;
  noSort?: boolean;
};

type Props = {
  title: string;
  path: string; // collection path, e.g. "/admin/accounts"
  idKey?: string; // default "id"
  columns: Column[];
  fields: Field[];
  editable?: boolean;
  deletable?: boolean;
  // More entries for the row's ⋯ menu, before Edit.
  actions?: RowAction<any>[];
  // Rows are deactivated instead of deleted: Deactivate and Reactivate in the
  // row menu, and the list opens filtered to active rows.
  lifecycle?: { resource: Resource; afterChange?: () => Promise<unknown> };
  // Where the list remembers its columns and sort; default the path.
  listId?: string;
  // What one row is called ("strategy"); default the title.
  noun?: { one: string; many: string };
  // The text the search box looks in; default every column's value.
  search?: (row: any) => string;
  // Create form only: given the values before and after a change, the fields
  // to set as a consequence (e.g. a code derived from two selects).
  derive?: (previous: Record<string, any>, next: Record<string, any>) => Record<string, any>;
  // Called with the created row once a create succeeds.
  onCreated?: (row: any) => void;
  // Show only some rows of the list.
  rowFilter?: (row: any) => boolean;
  // Hide the New button (default true).
  creatable?: boolean;
  // Edit saves with PUT and sends only changed fields; a number left empty is sent as null (clears it).
  partialPut?: boolean;
};

type Form = { values: Record<string, any>; set: (name: string, value: unknown) => void };

// Render the input for one field, resolving select options (incl. async optionsPath).
function FieldInput({ field, form }: { field: Field; form: Form }) {
  const remote = useList<any>(field.optionsPath ?? "", !!field.optionsPath);
  const v = form.values[field.name];
  const common = { label: field.label, required: field.required, description: field.description?.(form.values) };
  switch (field.type) {
    case "instrument":
      return (
        <InstrumentSelect
          label={field.label}
          required={field.required}
          value={(v as string) || null}
          onChange={(x) => form.set(field.name, x ?? "")}
          apiGet={api.get}
        />
      );
    case "number":
      return <NumberInput {...common} value={v ?? ""} onChange={(x) => form.set(field.name, x)} />;
    case "checkbox":
      return (
        <label className="flex items-start gap-2">
          <Checkbox checked={!!v} onCheckedChange={(on) => form.set(field.name, on === true)} className="mt-0.5" />
          <span className="flex flex-col">
            <span>{field.label}</span>
            {common.description && <span className="text-xs text-muted-foreground">{common.description}</span>}
          </span>
        </label>
      );
    case "select": {
      const opts =
        (typeof field.options === "function" ? field.options(form.values) : field.options) ??
        (remote.data ?? []).filter(field.optionFilter ?? (() => true)).map((r) => ({
          value: String(r[field.optionValue ?? "id"]),
          label: String(r[field.optionLabel ?? "code"]),
        }));
      return <Select {...common} data={opts} clearable value={v ? String(v) : null} onChange={(x) => form.set(field.name, x ?? "")} />;
    }
    default:
      return <TextField {...common} value={v ?? ""} onChange={(x) => form.set(field.name, x)} />;
  }
}

export function CrudResource({
  title, path, idKey = "id", columns, fields, editable, deletable, actions = [], lifecycle, derive, onCreated, rowFilter, creatable = true, partialPut,
  listId, noun, search,
}: Props) {
  const qc = useQueryClient();
  const list = useList<any>(path);
  const rows = list.data?.filter(rowFilter ?? (() => true));
  const [editing, setEditing] = useState<any | null>(null); // row being edited, or {} for create
  const isCreate = editing && !editing[idKey];

  const [values, setValues] = useState<Record<string, any>>({});
  const form: Form = {
    values,
    set: (name, value) =>
      setValues((previous) => {
        const next = { ...previous, [name]: value };
        // Create form only: fields derived from the others follow them.
        return isCreate && derive ? { ...next, ...derive(previous, next) } : next;
      }),
  };

  const open = (row: any | null) => {
    setValues(initialFormValues(fields, row));
    setEditing(row ?? {});
  };

  const save = useApiMutation(
    (vals: Record<string, any>) => {
      if (!isCreate && partialPut) {
        const body = changedOnly(vals, fields, editing);
        if (Object.keys(body).length === 0) return Promise.resolve(null); // nothing changed
        return api.put(`${path}/${editing[idKey]}`, body);
      }
      const body = cleanup(vals, fields, !!isCreate);
      return isCreate ? api.post(path, body) : api.patch(`${path}/${editing[idKey]}`, body);
    },
    {
      invalidate: [path],
      success: isCreate ? "Created" : "Updated",
      onDone: (row) => {
        setEditing(null);
        if (isCreate) onCreated?.(row);
      },
    },
  );

  const remove = useApiMutation((row: any) => api.del(`${path}/${row[idKey]}`), {
    invalidate: [path],
    success: "Deleted",
  });

  const setStatus = useMutation({
    mutationFn: async ({ row, status }: { row: any; status: string }) => {
      await api.patch(`${path}/${encodeURIComponent(String(row[idKey]))}`, { status });
      await lifecycle?.afterChange?.();
      return status;
    },
    onSuccess: (status) => notifyOk(isActive(status) ? "Reactivated" : "Deactivated"),
    onError: notifyError,
    onSettled: () => qc.invalidateQueries({ queryKey: [path] }),
  });

  const label = (r: any) => String(r.code ?? r[idKey]);
  const live = (r: any) => !lifecycle || isActive(r.status);
  const menu: RowAction<any>[] = [
    ...actions,
    ...(editable ? [{ label: "Edit", onSelect: open, hidden: (r: any) => !live(r) }] : []),
    ...(lifecycle ? [
      { label: "Reactivate", hidden: live, onSelect: (r: any) => setStatus.mutate({ row: r, status: "ACTIVE" }) },
      {
        label: "Deactivate", destructive: true, hidden: (r: any) => !live(r),
        confirm: {
          title: (r: any) => `Deactivate ${label(r)}?`,
          description: () => `Sets it to ${INACTIVE[lifecycle.resource]}. Its history stays; Reactivate brings it back.`,
        },
        onSelect: (r: any) => setStatus.mutate({ row: r, status: INACTIVE[lifecycle.resource] }),
      },
    ] : []),
    ...(deletable ? [{
      label: "Delete", destructive: true,
      confirm: { title: (r: any) => `Delete ${label(r)}?`, confirmLabel: "Delete" },
      onSelect: (r: any) => remove.mutate(r),
    }] : []),
  ];

  const value = (c: Column) => c.value ?? ((r: any) => cellValue(r[c.key]));
  const listColumns: ListColumn<any>[] = columns.map((c) => ({
    id: c.key,
    label: c.label,
    value: value(c),
    filter: c.filter ?? (c.key === "status" || c.key === "state" ? "list" : undefined),
    align: c.align,
    defaultHidden: c.defaultHidden,
    noSort: c.noSort,
    cell: c.render ?? ((r: any) => formatCell(r[c.key])),
  }));
  const one = noun ?? { one: title.toLowerCase().replace(/s$/, ""), many: title.toLowerCase() };

  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-base font-semibold">{title}</h2>
      <ListView
        id={listId ?? path}
        rows={rows}
        columns={listColumns}
        rowKey={(r) => String(r[idKey])}
        noun={one}
        search={search ?? ((r) => columns.map((c) => String(value(c)(r) ?? "")).join(" "))}
        initialFilters={lifecycle ? { status: { kind: "list", values: ["ACTIVE"] } } : undefined}
        actions={menu}
        onRowClick={editable ? (r) => { if (live(r)) open(r); } : undefined}
        primary={creatable && <Button size="sm" onClick={() => open(null)}><Plus />New {one.one}</Button>}
        loading={list.isLoading}
        error={list.error}
      />

      <Dialog open={!!editing} onOpenChange={(o) => { if (!o) setEditing(null); }}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader><DialogTitle>{isCreate ? `New ${one.one}` : `Edit ${label(editing ?? {})}`}</DialogTitle></DialogHeader>
          <form onSubmit={(e) => { e.preventDefault(); save.mutate(values); }} className="flex flex-col gap-3">
            {fields
              .filter((f) => (isCreate ? f.inCreate !== false : f.inEdit !== false))
              .map((f) => <FieldInput key={f.name} field={f} form={form} />)}
            <DialogFooter>
              <Button type="button" variant="outline" onClick={() => setEditing(null)}>Cancel</Button>
              <Button type="submit" disabled={save.isPending}>Save</Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}

/** A plain cell as the list sorts and filters it: booleans read yes/no. */
function cellValue(v: unknown): Cell {
  if (typeof v === "boolean") return v ? "yes" : "no";
  return v as Cell;
}

function formatCell(v: unknown): ReactNode {
  if (v === null || v === undefined || v === "") return <span className="text-muted-foreground">—</span>;
  if (typeof v === "boolean") return <Pill tone={v ? "buy" : "muted"}>{v ? "yes" : "no"}</Pill>;
  return String(v);
}

// Drop empty strings (so optional fields aren't sent as ""), coerce nothing else.
function cleanup(vals: Record<string, any>, fields: Field[], isCreate: boolean): Record<string, any> {
  const out: Record<string, any> = {};
  for (const f of fields) {
    if (isCreate ? f.inCreate === false : f.inEdit === false) continue;
    const v = vals[f.name];
    if (v === "" || v === undefined) {
      if (isCreate && f.required) out[f.name] = v;
      continue;
    }
    out[f.name] = v;
  }
  return out;
}
