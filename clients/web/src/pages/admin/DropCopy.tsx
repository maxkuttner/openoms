import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api } from "../../api/client";
import { notifyWarn, useApiMutation, useList } from "../../api/hooks";
import { CopyText, Notice, Spinner } from "../../components/common";
import { ConfirmButton } from "../../components/ConfirmButton";
import { MultiSelect, TextField } from "../../components/form";
import { Pill } from "../../components/status";
import { fmtLocal } from "../../tradeTimes";
import type { DropCopyChanged, DropCopyCreated, DropCopyRow, Portfolio } from "../../api/types";
import {
  DROP_COPY_PATH, EMPTY_FORM, connectedText, createBody, dropCopyPath, formFrom, formProblem, portfoliosText, queueText, updateBody, type DropCopyForm,
} from "../../dropCopy";

type Editing = { creating: true } | { creating: false; code: string };

/** The create and edit form. The code and the CompIDs are fixed after create. */
function FormDialog({ editing, initial, portfolios, onClose, onCreated }: {
  editing: Editing; initial: DropCopyForm; portfolios: Portfolio[]; onClose: () => void; onCreated: (c: DropCopyCreated) => void;
}) {
  const [f, setF] = useState(initial);
  const [error, setError] = useState<string | null>(null);
  const set = (p: Partial<DropCopyForm>) => { setF({ ...f, ...p }); setError(null); };
  const save = useApiMutation(
    () => (editing.creating ? api.post<DropCopyCreated>(DROP_COPY_PATH, createBody(f)) : api.patch<DropCopyChanged>(dropCopyPath(editing.code), updateBody(f))),
    {
      invalidate: [DROP_COPY_PATH],
      success: editing.creating ? "Session added" : "Session saved",
      onDone: (r) => {
        onClose();
        if (editing.creating) onCreated(r as DropCopyCreated);
        else if ((r as DropCopyChanged).sessions_logged_out > 0) notifyWarn(`${(r as DropCopyChanged).sessions_logged_out} FIX session(s) were logged out to apply the change.`);
      },
      onError: (e) => setError(String(e instanceof Error ? e.message : e)),
    },
  );
  const problem = formProblem(f, editing.creating);
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{editing.creating ? "Add a drop copy session" : `Edit ${editing.code}`}</DialogTitle>
          <DialogDescription>A read-only FIX session that receives execution reports. It cannot send orders.</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-3">
          <TextField label="Code" required value={f.code} disabled={!editing.creating} onChange={(v) => set({ code: v })} />
          <TextField label="Sender CompID" required value={f.senderCompId} disabled={!editing.creating} onChange={(v) => set({ senderCompId: v })}
            description="The CompID the client logs on with." />
          <TextField label="Target CompID" required value={f.targetCompId} disabled={!editing.creating} onChange={(v) => set({ targetCompId: v })}
            description="The CompID of the OMS in this session." />
          <div className="flex flex-col gap-1">
            <label htmlFor="dc-addresses" className="text-xs text-muted-foreground">Allowed addresses</label>
            <Textarea id="dc-addresses" value={f.addresses} rows={3} onChange={(e) => set({ addresses: e.currentTarget.value })} />
            <p className="text-xs text-muted-foreground">One per line or comma separated. Empty: any address.</p>
          </div>
          <MultiSelect label="Portfolios" data={portfolios.map((p) => ({ value: p.id, label: p.code }))} value={f.portfolioIds}
            onChange={(v) => set({ portfolioIds: v })} placeholder="All portfolios" description="Empty sends the events of every portfolio." />
          {!editing.creating && (
            <label className="flex items-center gap-2 text-sm">
              <Checkbox checked={f.enabled} onCheckedChange={(on) => set({ enabled: on === true })} /> Enabled
              <span className="text-xs text-muted-foreground">Disabling clears the queue.</span>
            </label>
          )}
          {error && <p role="alert" className="text-xs text-sell">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>Cancel</Button>
          <Button disabled={problem !== null || save.isPending} title={problem ?? undefined} onClick={() => save.mutate(undefined)}>
            {save.isPending ? <Spinner /> : "Save"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** The password is shown here once; only its hash is stored. */
function PasswordDialog({ created, onClose }: { created: DropCopyCreated; onClose: () => void }) {
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Password for {created.session.code}</DialogTitle>
          <DialogDescription>Copy it now. It is shown once and cannot be read again.</DialogDescription>
        </DialogHeader>
        <CopyText value={created.password} label="Password" />
        {created.sessions_logged_out > 0 && (
          <Notice tone="info">{created.sessions_logged_out} FIX session(s) were logged out to apply the change.</Notice>
        )}
        <DialogFooter><Button onClick={onClose}>Done</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function DropCopyPage() {
  // Refetched so the connected status stays current.
  const sessions = useQuery<DropCopyRow[]>({ queryKey: [DROP_COPY_PATH], queryFn: () => api.get<DropCopyRow[]>(DROP_COPY_PATH), refetchInterval: 5000 });
  const portfolios = useList<Portfolio>("/admin/portfolios").data ?? [];
  const nameOf = (id: string) => portfolios.find((p) => p.id === id)?.code ?? id.slice(0, 8);
  const [editing, setEditing] = useState<{ editing: Editing; initial: DropCopyForm } | null>(null);
  const [created, setCreated] = useState<DropCopyCreated | null>(null);
  const remove = useApiMutation((code: string) => api.del(dropCopyPath(code)), { invalidate: [DROP_COPY_PATH], success: "Session deleted" });
  const rows = sessions.data ?? [];

  return (
    <div className="flex flex-col gap-3">
      <div className="flex items-center justify-between">
        <p className="text-sm text-muted-foreground">Read-only FIX sessions that get a copy of execution reports. Any order sent on one is rejected.</p>
        <Button size="xs" onClick={() => setEditing({ editing: { creating: true }, initial: EMPTY_FORM })}>Add session</Button>
      </div>
      {sessions.isError && <Notice title="Could not load the sessions.">{String(sessions.error)}</Notice>}
      {sessions.isLoading ? <Spinner /> : (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Code</TableHead><TableHead>CompIDs</TableHead><TableHead>Portfolios</TableHead><TableHead>Status</TableHead>
                <TableHead className="text-right">Queued</TableHead><TableHead>Oldest queued</TableHead><TableHead />
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((r) => (
                <TableRow key={r.code}>
                  <TableCell>{r.code}</TableCell>
                  <TableCell className="num text-xs">{r.sender_comp_id} to {r.target_comp_id}</TableCell>
                  <TableCell className="max-w-56 whitespace-normal">{portfoliosText(r, nameOf)}</TableCell>
                  <TableCell><Pill tone={r.connected ? "buy" : "muted"}>{connectedText(r)}</Pill></TableCell>
                  <TableCell className="num text-right">{queueText(r)}</TableCell>
                  <TableCell>{r.oldest_queued_at ? fmtLocal(r.oldest_queued_at) : "—"}</TableCell>
                  <TableCell>
                    <div className="flex justify-end gap-2">
                      <Button size="xs" variant="secondary" onClick={() => setEditing({ editing: { creating: false, code: r.code }, initial: formFrom(r) })}>Edit</Button>
                      <ConfirmButton size="xs" variant="secondary" title={`Delete ${r.code}?`} description="The session and its queue are deleted. Unsent reports are lost."
                        confirmLabel="Delete" disabled={remove.isPending} onConfirm={() => remove.mutate(r.code)}>
                        Delete
                      </ConfirmButton>
                    </div>
                  </TableCell>
                </TableRow>
              ))}
              {rows.length === 0 && <TableRow><TableCell colSpan={7} className="py-4 text-center text-muted-foreground">No drop copy sessions.</TableCell></TableRow>}
            </TableBody>
          </Table>
        </div>
      )}
      {editing && (
        <FormDialog key={editing.editing.creating ? "new" : editing.editing.code} editing={editing.editing} initial={editing.initial}
          portfolios={portfolios} onClose={() => setEditing(null)} onCreated={setCreated} />
      )}
      {created && <PasswordDialog created={created} onClose={() => setCreated(null)} />}
    </div>
  );
}
