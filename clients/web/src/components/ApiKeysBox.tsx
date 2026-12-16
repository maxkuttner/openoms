import { useEffect, useRef, useState } from "react";
import { Check, Copy, Trash2 } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ConfirmButton } from "./ConfirmButton";
import { CopyText, FormRow, Notice, Spinner } from "./common";

/** One API key as the box shows it; `secret` only right after creation. */
export type ApiKey = { key_id: string; name: string | null; created_at: string; secret?: string | null };

/** Where the box reads and writes keys: your own (Trade → API keys) or one user's (Admin Panel). */
export type ApiKeysSource = {
  list: () => Promise<ApiKey[]>;
  create: (name: string) => Promise<ApiKey>;
  revoke: (keyId: string) => Promise<unknown>;
  errorText: (e: unknown) => string;
};

/** "2026-12-16 06:31 PM", local time. */
function stamp(iso: string): string {
  const d = new Date(iso);
  const pad = (n: number) => String(n).padStart(2, "0");
  const h = d.getHours() % 12 || 12;
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(h)}:${pad(d.getMinutes())} ${d.getHours() < 12 ? "AM" : "PM"}`;
}

function CopyIcon({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <Button type="button" variant="ghost" size="icon-xs" aria-label={label}
      onClick={() => void navigator.clipboard.writeText(value).then(() => { setCopied(true); setTimeout(() => setCopied(false), 1500); })}>
      {copied ? <Check /> : <Copy />}
    </Button>
  );
}

/**
 * "API keys": list, create and revoke the keys that act as one user, with that
 * user's group access. Used by Trade → API keys (your own keys), the Admin
 * Panel's API keys page and a user's page (any user's keys).
 */
export function ApiKeysBox({ source, idPrefix = "key", canCreate = true, userCode }: {
  source: ApiKeysSource; idPrefix?: string; canCreate?: boolean;
  /** Shown as the "User ID" badge next to the title. */
  userCode?: string;
}) {
  const [keys, setKeys] = useState<ApiKey[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  // Loads once per mount: callers give the box a `key` per user, so switching
  // users mounts a fresh box rather than re-running this on every render.
  const src = useRef(source);
  src.current = source;
  const load = () => src.current.list().then(setKeys, (e) => setError(src.current.errorText(e)));
  useEffect(() => { void load(); }, []);

  const act = async (fn: () => Promise<unknown>) => {
    setError(null);
    try { await fn(); await load(); } catch (e) { setError(src.current.errorText(e)); }
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center gap-3">
        <h2 className="text-lg font-semibold">API keys</h2>
        {userCode && (
          <Badge variant="secondary" className="gap-1 font-normal">
            User ID: <span className="num">{userCode}</span>
            <CopyIcon value={userCode} label="Copy user ID" />
          </Badge>
        )}
        {canCreate && <Button className="ml-auto" onClick={() => setCreating(true)}>Create new key</Button>}
      </div>
      {error && <Notice>{error}</Notice>}
      <div className="rounded-md border bg-card">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Name</TableHead>
              <TableHead>API key</TableHead>
              <TableHead>Created</TableHead>
              <TableHead className="text-right">Action</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {keys === null ? (
              <TableRow><TableCell colSpan={4}><Spinner /></TableCell></TableRow>
            ) : keys.length === 0 ? (
              <TableRow><TableCell colSpan={4} className="py-4 text-center text-muted-foreground">No keys.</TableCell></TableRow>
            ) : keys.map((k) => (
              <TableRow key={k.key_id}>
                <TableCell>{k.name ?? "—"}</TableCell>
                <TableCell>
                  <div className="flex items-center gap-1">
                    <code className="num">{k.key_id}</code>
                    <CopyIcon value={k.key_id} label={`Copy ${k.key_id}`} />
                  </div>
                </TableCell>
                <TableCell className="num">{stamp(k.created_at)}</TableCell>
                <TableCell className="text-right">
                  <ConfirmButton variant="ghost" size="icon-xs" aria-label={`Revoke ${k.key_id}`}
                    title={`Revoke ${k.name ?? k.key_id}?`} description="Programs using this key stop working at once."
                    confirmLabel="Revoke" onConfirm={() => act(() => src.current.revoke(k.key_id))}>
                    <Trash2 className="text-muted-foreground" />
                  </ConfirmButton>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      {creating && (
        <CreateKeyDialog idPrefix={idPrefix} onClose={() => setCreating(false)}
          create={async (name) => { const k = await src.current.create(name); await load(); return k; }}
          errorText={(e) => src.current.errorText(e)} />
      )}
    </div>
  );
}

/** Name the key, then show the full key once. */
function CreateKeyDialog({ idPrefix, create, errorText, onClose }: {
  idPrefix: string; create: (name: string) => Promise<ApiKey>; errorText: (e: unknown) => string; onClose: () => void;
}) {
  const [name, setName] = useState("");
  const [created, setCreated] = useState<ApiKey | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const submit = async () => {
    setBusy(true);
    setError(null);
    try { setCreated(await create(name.trim())); } catch (e) { setError(errorText(e)); } finally { setBusy(false); }
  };
  return (
    <Dialog open onOpenChange={(o) => { if (!o) onClose(); }}>
      <DialogContent aria-describedby={undefined}>
        <DialogHeader>
          <DialogTitle>{created?.secret ? "Copy the key now: it is shown once" : "Create new key"}</DialogTitle>
        </DialogHeader>
        {created?.secret ? (
          <CopyText value={`${created.key_id}.${created.secret}`} />
        ) : (
          <form id={`${idPrefix}-create`} onSubmit={(e) => { e.preventDefault(); void submit(); }}>
            <FormRow label="Name" htmlFor={`${idPrefix}-name`}>
              <Input id={`${idPrefix}-name`} value={name} onChange={(e) => setName(e.currentTarget.value)} autoFocus />
            </FormRow>
          </form>
        )}
        {error && <Notice>{error}</Notice>}
        <DialogFooter>
          {created?.secret ? (
            <Button onClick={onClose}>Done</Button>
          ) : (
            <Button type="submit" form={`${idPrefix}-create`} disabled={busy}>{busy ? "Creating…" : "Create"}</Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
