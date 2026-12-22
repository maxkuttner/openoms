import { useEffect, useRef, useState } from "react";
import { Check, Copy, Plus } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { ListView, type ListColumn, type RowAction } from "./ListView";
import { CopyText, FormRow, Notice } from "./common";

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
export function ApiKeysBox({ source, idPrefix = "key", canCreate = true }: {
  source: ApiKeysSource; idPrefix?: string; canCreate?: boolean;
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

  const columns: ListColumn<ApiKey>[] = [
    { id: "name", label: "Name", value: (k) => k.name, filter: "text", cell: (k) => k.name ?? "—" },
    {
      id: "key", label: "API key", value: (k) => k.key_id, filter: "text",
      cell: (k) => (
        <div className="flex items-center gap-1">
          <code className="num">{k.key_id}</code>
          <CopyIcon value={k.key_id} label={`Copy ${k.key_id}`} />
        </div>
      ),
    },
    { id: "created", label: "Created", value: (k) => k.created_at, className: "num", cell: (k) => stamp(k.created_at) },
  ];
  const actions: RowAction<ApiKey>[] = [
    {
      label: "Revoke",
      destructive: true,
      confirm: {
        title: (k) => `Revoke ${k.name ?? k.key_id}?`,
        description: () => "Programs using this key stop working at once.",
        confirmLabel: "Revoke",
      },
      onSelect: (k) => act(() => src.current.revoke(k.key_id)),
    },
  ];

  return (
    <div className="flex flex-col gap-4">
      <h2 className="text-lg font-semibold">API keys</h2>
      {error && <Notice>{error}</Notice>}
      <ListView
        id={`${idPrefix}-api-keys`}
        rows={keys ?? undefined}
        columns={columns}
        rowKey={(k) => k.key_id}
        noun={{ one: "key", many: "keys" }}
        search={(k) => `${k.name ?? ""} ${k.key_id}`}
        searchPlaceholder="Search name or key…"
        initialSort={{ id: "created", dir: "desc" }}
        actions={actions}
        primary={canCreate ? <Button size="sm" onClick={() => setCreating(true)}><Plus />Create new key</Button> : undefined}
        loading={keys === null}
        empty="No keys."
      />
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
