import { useState } from "react";
import { useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { Plus } from "lucide-react";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api } from "../../api/client";
import { hasGrant } from "../../accessGrants";
import { useSession } from "../../shell/session";
import { notifyError, notifyOk } from "../../api/hooks";
import { CopyText, Notice } from "../../components/common";
import { ListView, type ListColumn, type RowAction } from "../../components/ListView";
import { TextField } from "../../components/form";
import { Drawer, Modal } from "../../components/overlay";
import { Pill } from "../../components/status";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import {
  BASE,
  createReported,
  gapSummary,
  getBatches,
  getFills,
  getStatus,
  archiveReported,
  listReported,
  patchReported,
  revokeToken,
  rotateToken,
  staleLabel,
  tokenActions,
  type ReportedFill,
  type ReportedStatus,
  type ReportedStrategy,
} from "../../reported";

/** Shows a freshly issued token; it cannot be fetched again. */
function TokenModal({ code, token, onClose }: { code: string; token: string; onClose: () => void }) {
  return (
    <Modal open onClose={onClose} title={`Report token — ${code}`} footer={<Button onClick={onClose}>Done</Button>}>
      <Notice tone="info">This token is shown once. Copy it now; rotate it to get a new one.</Notice>
      <CopyText value={token} label="Bearer token" />
    </Modal>
  );
}

/** "New strategy": a dialog from the list's toolbar. */
function NewStrategy({ onCreated }: { onCreated: (code: string, token: string) => void }) {
  const qc = useQueryClient();
  const [open, setOpen] = useState(false);
  const [code, setCode] = useState("");
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const ready = !!code.trim() && !!name.trim();
  const submit = () => {
    setBusy(true);
    createReported(api.post, { code: code.trim(), name: name.trim() })
      .then((r) => { setCode(""); setName(""); setOpen(false); onCreated(r.code, r.token); })
      .catch(notifyError)
      .finally(() => { setBusy(false); qc.invalidateQueries({ queryKey: [BASE] }); });
  };
  return (
    <>
      <Button size="sm" onClick={() => setOpen(true)}><Plus />New strategy</Button>
      <Modal
        open={open}
        onClose={() => setOpen(false)}
        title="New strategy"
        description="Creates the strategy, a private portfolio and a reporting token. The token is shown once."
        footer={<>
          <Button variant="outline" onClick={() => setOpen(false)}>Cancel</Button>
          <Button disabled={busy || !ready} onClick={submit}>{busy ? "Creating…" : "Create"}</Button>
        </>}
      >
        <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); if (ready && !busy) submit(); }}>
          <TextField label="Code" required value={code} onChange={setCode} />
          <TextField label="Name" required value={name} onChange={setName} />
          <button type="submit" hidden />
        </form>
      </Modal>
    </>
  );
}

function FillsTable({ code }: { code: string }) {
  const [cursors, setCursors] = useState<(string | null)[]>([null]);
  const before = cursors[cursors.length - 1];
  const page = useQuery({ queryKey: [BASE, code, "fills", before], queryFn: () => getFills(api.get, code, before) });
  const fills: ReportedFill[] = page.data?.fills ?? [];
  return (
    <div className="flex flex-col gap-2">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Venue</TableHead><TableHead>Account</TableHead><TableHead>Exec id</TableHead><TableHead>Symbol</TableHead>
            <TableHead>Side</TableHead><TableHead>Qty</TableHead><TableHead>Price</TableHead><TableHead>Fee</TableHead><TableHead>Trade time</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {fills.map((f) => (
            <TableRow key={f.id}>
              <TableCell>{f.venue}</TableCell>
              <TableCell>{f.account_ref}</TableCell>
              <TableCell className="font-mono text-xs">{f.exec_id}</TableCell>
              <TableCell>{f.symbol}</TableCell>
              <TableCell>{f.side}</TableCell>
              <TableCell className="num">{f.qty}</TableCell>
              <TableCell className="num">{f.price}</TableCell>
              <TableCell className="num">{f.fee == null ? "—" : `${f.fee}${f.fee_asset ? ` ${f.fee_asset}` : ""}`}</TableCell>
              <TableCell>{new Date(f.trade_time).toLocaleString()}</TableCell>
            </TableRow>
          ))}
          {fills.length === 0 && (
            <TableRow><TableCell colSpan={9} className="text-center text-muted-foreground">No fills.</TableCell></TableRow>
          )}
        </TableBody>
      </Table>
      <div className="flex gap-2">
        <Button size="xs" variant="secondary" disabled={cursors.length === 1} onClick={() => setCursors(cursors.slice(0, -1))}>Newer</Button>
        <Button size="xs" variant="secondary" disabled={!page.data?.next_before}
          onClick={() => setCursors([...cursors, page.data!.next_before])}>Older</Button>
      </div>
    </div>
  );
}

function StaleAfter({ row }: { row: ReportedStrategy }) {
  const qc = useQueryClient();
  const [value, setValue] = useState(String(row.stale_after_secs));
  const secs = Number.parseInt(value, 10);
  const save = () =>
    patchReported(api.patch, row.code, secs)
      .then(() => notifyOk("Saved"))
      .catch(notifyError)
      .finally(() => qc.invalidateQueries({ queryKey: [BASE] }));
  return (
    <div className="flex items-end gap-2">
      <TextField label="Stale after (seconds)" value={value} onChange={setValue} />
      <Button size="xs" variant="secondary" disabled={!Number.isInteger(secs) || secs <= 0 || secs === row.stale_after_secs} onClick={save}>Save</Button>
    </div>
  );
}

function BatchesTable({ code }: { code: string }) {
  const batches = useQuery({ queryKey: [BASE, code, "batches"], queryFn: () => getBatches(api.get, code) });
  if ((batches.data ?? []).length === 0) return <p className="text-sm text-muted-foreground">No batches.</p>;
  return (
    <Table>
      <TableHeader>
        <TableRow><TableHead>Batch</TableHead><TableHead>Sequence</TableHead><TableHead>Received</TableHead><TableHead>Booked</TableHead><TableHead>Duplicate</TableHead><TableHead>Broken</TableHead></TableRow>
      </TableHeader>
      <TableBody>
        {batches.data!.map((b) => (
          <TableRow key={b.batch_id}>
            <TableCell className="font-mono text-xs">{b.batch_id}</TableCell>
            <TableCell>{b.sequence ?? "—"}{b.sequence_gap && <Pill tone="sell" className="ml-1">gap</Pill>}</TableCell>
            <TableCell>{new Date(b.received_at).toLocaleString()}</TableCell>
            <TableCell className="num">{b.booked}</TableCell>
            <TableCell className="num">{b.duplicate}</TableCell>
            <TableCell className="num">{b.broken}</TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

type Row = { row: ReportedStrategy; status: ReportedStatus | undefined };

/** Reporting health in one word: archived, ok, stale …, never reported. */
const health = (r: Row): string => (r.row.archived_at ? "archived" : r.status ? staleLabel(r.status) : "");
const healthTone = (h: string) => (h === "ok" ? "buy" : h === "archived" || h === "" ? "muted" : "warn");

/** One strategy's fills, batches and settings, in a panel from the right. */
function StrategyDetail({ row, status, onClose }: { row: ReportedStrategy; status: ReportedStatus | undefined; onClose: () => void }) {
  return (
    <Drawer open onClose={onClose} title={`${row.code} — ${row.name}`} className="w-full sm:max-w-3xl">
      <div className="flex flex-col gap-4 px-4 pb-4">
        {status && status.stale && <Notice tone="error">{status.last_report_at ? `No report for longer than ${row.stale_after_secs}s.` : "This strategy has never reported."}</Notice>}
        {status && status.gaps.length > 0 && <Notice tone="error" title="Sequence gaps">{gapSummary(status.gaps)}</Notice>}
        {!row.archived_at && <StaleAfter row={row} />}
        <h3 className="text-sm font-semibold">Fills</h3>
        <FillsTable code={row.code} />
        <h3 className="text-sm font-semibold">Batches</h3>
        <BatchesTable code={row.code} />
      </div>
    </Drawer>
  );
}

/** Strategies that trade outside the OMS and report their fills to it. */
export function StrategiesPage() {
  const qc = useQueryClient();
  const list = useQuery({ queryKey: [BASE], queryFn: () => listReported(api.get) });
  const all = list.data ?? [];
  const statuses = useQueries({
    queries: all.map((r) => ({ queryKey: [BASE, r.code, "status"], queryFn: () => getStatus(api.get, r.code), refetchInterval: 30_000, enabled: !r.archived_at })),
  });
  const rows: Row[] | undefined = list.data && all.map((row, i) => ({ row, status: statuses[i]?.data }));
  const [token, setToken] = useState<{ code: string; token: string } | null>(null);
  const [open, setOpen] = useState<string | null>(null);
  const show = (code: string, t: string) => setToken({ code, token: t });
  const { me } = useSession();
  const canTokens = hasGrant(me, "strategy_tokens");
  const refresh = (code: string) => qc.invalidateQueries({ queryKey: [BASE, code, "status"] });
  const columns: ListColumn<Row>[] = [
    { id: "code", label: "Code", value: (r) => r.row.code, filter: "text" },
    { id: "name", label: "Name", value: (r) => r.row.name, filter: "text", className: "text-muted-foreground" },
    { id: "status", label: "Status", value: (r) => (r.row.archived_at ? "Archived" : "Active"), filter: "list" },
    { id: "health", label: "Reporting", value: health, filter: "list", cell: (r) => { const h = health(r); return h ? <Pill tone={healthTone(h)}>{h}</Pill> : null; } },
    { id: "last_report", label: "Last report", value: (r) => r.status?.last_report_at ?? null, cell: (r) => (r.status?.last_report_at ? new Date(r.status.last_report_at).toLocaleString() : r.status ? "never" : "") },
    { id: "last_sequence", label: "Last sequence", value: (r) => r.status?.last_sequence ?? null, align: "right", filter: "range" },
    { id: "open_breaks", label: "Open breaks", value: (r) => r.status?.open_breaks ?? null, align: "right", filter: "range",
      cell: (r) => <span className={cn(r.status && r.status.open_breaks > 0 && "text-sell")}>{r.status?.open_breaks ?? ""}</span> },
    { id: "token", label: "Token", value: (r) => (r.row.archived_at || !r.status ? "" : r.status.token_active ? "active" : "none"), filter: "list",
      cell: (r) => (r.row.archived_at || !r.status ? null : <Pill tone={r.status.token_active ? "buy" : "sell"}>{r.status.token_active ? "active" : "none"}</Pill>) },
    { id: "stale_after", label: "Stale after", value: (r) => r.row.stale_after_secs, align: "right", cell: (r) => `${r.row.stale_after_secs}s`, defaultHidden: true },
    { id: "managed", label: "Management", value: () => "Self-managed", cell: () => (
      <Tooltip>
        <TooltipTrigger asChild><span><Pill tone="warn">Self-managed / unverified</Pill></span></TooltipTrigger>
        <TooltipContent>The OMS books the fills this strategy reports. It does not see the venue.</TooltipContent>
      </Tooltip>
    ) },
  ];
  const active = (r: Row) => !r.row.archived_at && canTokens;
  const actions: RowAction<Row>[] = [
    { label: "Fills, batches and settings", onSelect: (r) => setOpen(r.row.code) },
    {
      label: (r) => tokenActions(r.status).rotateLabel, hidden: (r) => !active(r),
      confirm: { title: (r) => `${tokenActions(r.status).rotateLabel} for ${r.row.code}?`, description: () => "Any current token stops working." },
      onSelect: (r) => rotateToken(api.post, r.row.code).then((t) => { refresh(r.row.code); show(r.row.code, t.token); }).catch(notifyError),
    },
    {
      label: "Revoke token", destructive: true, hidden: (r) => !active(r) || !tokenActions(r.status).canRevoke,
      confirm: { title: (r) => `Revoke ${r.row.code}'s token?`, description: () => "Reports are refused until you issue a new token.", confirmLabel: "Revoke" },
      onSelect: (r) => revokeToken(api.del, r.row.code).then(() => { refresh(r.row.code); notifyOk(`${r.row.code}: token revoked`); }).catch(notifyError),
    },
    {
      label: "Archive", destructive: true, hidden: (r) => !active(r),
      confirm: {
        title: (r) => `Archive ${r.row.code}?`,
        description: () => "Revokes its tokens and hides it from the active list. Fills, batches and its portfolio are kept. This cannot be undone here.",
      },
      onSelect: (r) => archiveReported(api.post, r.row.code)
        .then(() => { qc.invalidateQueries({ queryKey: [BASE] }); notifyOk(`${r.row.code}: archived`); })
        .catch(notifyError),
    },
  ];
  const opened = rows?.find((r) => r.row.code === open);
  return (
    <div className="flex flex-col gap-4">
      <ListView
        id="trade-strategies"
        rows={rows}
        columns={columns}
        rowKey={(r) => r.row.code}
        noun={{ one: "strategy", many: "strategies" }}
        search={(r) => `${r.row.code} ${r.row.name}`}
        searchPlaceholder="Search code or name…"
        initialFilters={{ status: { kind: "list", values: ["Active"] } }}
        actions={actions}
        onRowClick={(r) => setOpen(r.row.code)}
        selected={(r) => r.row.code === open}
        primary={hasGrant(me, "strategies") && <NewStrategy onCreated={show} />}
        loading={list.isLoading}
        error={list.error}
        empty="No reported strategies yet."
      />
      {opened && <StrategyDetail row={opened.row} status={opened.status} onClose={() => setOpen(null)} />}
      {token && <TokenModal code={token.code} token={token.token} onClose={() => setToken(null)} />}
    </div>
  );
}
