import { useEffect, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, ApiError } from "../../api/client";
import { useApiMutation, useList } from "../../api/hooks";
import type { Portfolio } from "../../api/types";
import { FormRow, Notice, Spinner } from "../../components/common";
import { ConfirmButton } from "../../components/ConfirmButton";
import { MultiSelect, NumberInput, Select, TextField } from "../../components/form";
import { InstrumentSelect } from "../../components/InstrumentSelect";
import {
  ASSET_CLASSES, INSTRUMENT_CLASSES, complianceError, hasRule, instrumentLabel, isStale, STALE_MESSAGE, unknownRules, portfolioBody, portfolioChanged, portfolioForm, restrictedBody,
  restrictedChanged, restrictionSummary, ruleLabel, toggleRule, validateApproval, validateRestriction,
  type PortfolioCompliance, type PortfolioForm, type RestrictedInstrument, type Rule,
} from "../../compliance";

const errText = (e: unknown) => (e instanceof ApiError ? complianceError(e.status, e.message) : e instanceof Error ? e.message : String(e));

export function CompliancePage() {
  return (
    <div className="flex flex-col gap-8">
      <RestrictedList />
      <PortfolioRules />
    </div>
  );
}

const MODES = [
  { value: "BLOCK", label: "Block for everyone" },
  { value: "ALLOW_GROUPS", label: "Allow only some groups" },
];

const RESTRICTED = "/admin/restricted-instruments";

function RestrictedList() {
  const list = useList<RestrictedInstrument>(RESTRICTED);
  const groups = useList<{ id: string; name: string }>("/admin/groups");
  const [editing, setEditing] = useState<{ row: RestrictedInstrument; isNew: boolean } | null>(null);
  const [error, setError] = useState<string | null>(null);

  const save = useApiMutation(
    (r: RestrictedInstrument) => {
      if (!editing!.isNew && !restrictedChanged(editing!.row, r)) return Promise.resolve(null);
      return api.put(`${RESTRICTED}/${r.instrument_id}`, restrictedBody(r));
    },
    { invalidate: [RESTRICTED], success: "Saved", onDone: () => setEditing(null), onError: (e) => setError(errText(e)) },
  );
  const remove = useApiMutation((r: RestrictedInstrument) => api.del(`${RESTRICTED}/${r.instrument_id}`), {
    invalidate: [RESTRICTED], success: "Removed",
  });
  const open = (row: RestrictedInstrument, isNew: boolean) => { setError(null); setEditing({ row, isNew }); };
  const set = (patch: Partial<RestrictedInstrument>) => setEditing((e) => e && { ...e, row: { ...e.row, ...patch } });
  const row = editing?.row;
  const problem = row && (row.instrument_id ? validateRestriction(row) : "Pick an instrument.");

  return (
    <div className="flex flex-col gap-3">
      <div className="flex items-center justify-between">
        <h2 className="text-sm font-semibold">Restricted instruments</h2>
        <Button size="sm" onClick={() => open({ instrument_id: 0, mode: "BLOCK", group_ids: [], reason: null }, true)}>New</Button>
      </div>
      {list.isLoading ? <Spinner /> : (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Instrument</TableHead><TableHead>Who may open it</TableHead><TableHead>Reason</TableHead><TableHead />
              </TableRow>
            </TableHeader>
            <TableBody>
              {(list.data ?? []).map((r) => (
                <TableRow key={r.instrument_id}>
                  <TableCell>{instrumentLabel(r)}</TableCell>
                  <TableCell>{restrictionSummary(r, groups.data ?? [])}</TableCell>
                  <TableCell>{r.reason ?? <span className="text-muted-foreground">—</span>}</TableCell>
                  <TableCell>
                    <div className="flex justify-end gap-1.5">
                      <Button size="xs" variant="secondary" onClick={() => open(r, false)}>Edit</Button>
                      <ConfirmButton size="xs" variant="ghost" className="text-sell" title="Remove this restriction?"
                        confirmLabel="Remove" onConfirm={() => remove.mutate(r)}>Remove</ConfirmButton>
                    </div>
                  </TableCell>
                </TableRow>
              ))}
              {(list.data ?? []).length === 0 && (
                <TableRow><TableCell colSpan={4} className="py-4 text-center text-muted-foreground">No restricted instruments.</TableCell></TableRow>
              )}
            </TableBody>
          </Table>
        </div>
      )}
      <Dialog open={!!editing} onOpenChange={(o) => { if (!o) setEditing(null); }}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader><DialogTitle>{editing?.isNew ? "New restriction" : "Edit restriction"}</DialogTitle></DialogHeader>
          {row && (
            <form onSubmit={(e) => { e.preventDefault(); if (!problem) save.mutate(row); }} className="flex flex-col gap-3">
              {editing!.isNew ? (
                <InstrumentSelect label="Instrument" required apiGet={api.get} value={row.instrument_id ? String(row.instrument_id) : null}
                  onChange={(v) => set({ instrument_id: v ? Number(v) : 0 })} />
              ) : (
                <p className="text-sm">{instrumentLabel(row)}</p>
              )}
              <Select label="Mode" data={MODES} value={row.mode} onChange={(v) => set({ mode: v === "ALLOW_GROUPS" ? "ALLOW_GROUPS" : "BLOCK" })} />
              {row.mode === "ALLOW_GROUPS" && (
                <MultiSelect label="Groups that may open it" data={(groups.data ?? []).map((g) => ({ value: g.id, label: g.name }))}
                  value={row.group_ids} onChange={(v) => set({ group_ids: v })} />
              )}
              <TextField label="Reason" value={row.reason ?? ""} onChange={(v) => set({ reason: v })}
                description="Shown to the trader when an order is blocked. Empty clears it." />
              {(problem || error) && <Notice>{error ?? problem}</Notice>}
              <DialogFooter>
                <Button type="button" variant="outline" onClick={() => setEditing(null)}>Cancel</Button>
                <Button type="submit" disabled={save.isPending || !!problem}>Save</Button>
              </DialogFooter>
            </form>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}

function PortfolioRules() {
  const portfolios = useList<Portfolio>("/admin/portfolios");
  const [id, setId] = useState<string | null>(null);
  return (
    <div className="flex flex-col gap-3">
      <h2 className="text-sm font-semibold">Portfolio rules</h2>
      <Select className="max-w-xs" label="Portfolio" value={id} onChange={setId}
        data={(portfolios.data ?? []).map((p) => ({ value: p.id, label: p.code }))} />
      {id && <PortfolioPanel key={id} id={id} />}
    </div>
  );
}

function PortfolioPanel({ id }: { id: string }) {
  const path = `/admin/portfolios/${id}/compliance`;
  const q = useQuery<PortfolioCompliance>({ queryKey: [path], queryFn: () => api.get<PortfolioCompliance>(path), refetchOnWindowFocus: false });
  const [base, setBase] = useState<PortfolioCompliance | null>(null); // what the form was loaded from
  const [form, setForm] = useState<PortfolioForm | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = (d: PortfolioCompliance) => { setBase(d); setForm(portfolioForm(d)); setError(null); };
  // Fill the form on the first load only; later refetches must not wipe edits.
  useEffect(() => { if (q.data && !base) load(q.data); }, [q.data, base]);

  const save = useApiMutation(
    async (f: PortfolioForm) => {
      const fresh = await api.get<PortfolioCompliance>(path);
      if (isStale(base!, fresh)) throw new Error(STALE_MESSAGE);
      if (portfolioChanged(base!, f)) await api.put(path, portfolioBody(f));
      return api.get<PortfolioCompliance>(path);
    },
    { invalidate: [path], success: "Saved", onDone: (d) => load(d as PortfolioCompliance), onError: (e) => setError(errText(e)) },
  );

  if (q.isLoading || !form) return <Spinner />;
  const problem = form.approval_on ? validateApproval(form) : null;
  const check = (rule: Rule) => (
    <label key={`${rule.kind}${rule.value ?? ""}`} className="flex items-center gap-2 text-sm">
      <Checkbox checked={hasRule(form.rules, rule)} onCheckedChange={(on) => setForm({ ...form, rules: toggleRule(form.rules, rule, on === true) })} />
      {ruleLabel(rule)}
    </label>
  );

  return (
    <div className="flex max-w-xl flex-col gap-4 rounded-md border p-4">
      <FormRow label="Rules">
        <div className="grid grid-cols-2 gap-2">
          {check({ kind: "LONG_ONLY" })}
          {INSTRUMENT_CLASSES.map((v) => check({ kind: "NO_INSTRUMENT_CLASS", value: v }))}
          {ASSET_CLASSES.map((v) => check({ kind: "NO_ASSET_CLASS", value: v }))}
        </div>
      </FormRow>
      {unknownRules(form.rules).map((r) => (
        <div key={`${r.kind}${r.value ?? ""}`} className="flex items-center justify-between text-sm">
          <span className="text-muted-foreground">Unrecognised rule: {r.kind}{r.value ? ` ${r.value}` : ""}</span>
          <Button size="xs" variant="ghost" className="text-sell" onClick={() => setForm({ ...form, rules: toggleRule(form.rules, r, false) })}>Remove</Button>
        </div>
      ))}
      <label className="flex items-center gap-2 text-sm">
        <Checkbox checked={form.approval_on} onCheckedChange={(on) => setForm({ ...form, approval_on: on === true })} />
        Hold large orders for approval
      </label>
      {form.approval_on && (
        <div className="grid grid-cols-2 gap-3">
          <NumberInput label="Threshold" min={0} value={form.threshold_notional || ""}
            description={`Notional above this is held, in ${q.data?.base_currency ?? "the base currency (not set)"}.`}
            onChange={(v) => setForm({ ...form, threshold_notional: v === "" ? 0 : Number(v) })} />
          <NumberInput label="Expires after (minutes)" min={1} max={10080} value={form.expires_after_minutes}
            description="A held order is canceled after this."
            onChange={(v) => setForm({ ...form, expires_after_minutes: v === "" ? NaN : Number(v) })} />
        </div>
      )}
      {(problem || error) && <Notice>{error ?? problem}</Notice>}
      <div className="flex justify-end gap-2">
        {error === STALE_MESSAGE && <Button size="sm" variant="outline" onClick={() => q.refetch().then((r) => r.data && load(r.data))}>Reload</Button>}
        <Button size="sm" disabled={save.isPending || !!problem} onClick={() => { setError(null); save.mutate(form); }}>Save</Button>
      </div>
    </div>
  );
}
