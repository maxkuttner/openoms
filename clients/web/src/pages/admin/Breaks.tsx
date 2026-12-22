import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { api } from "../../api/client";
import { useApiMutation, useList } from "../../api/hooks";
import { Spinner } from "../../components/common";
import { ListView, type ListColumn, type RowAction } from "../../components/ListView";
import { Modal } from "../../components/overlay";
import { Select } from "../../components/form";
import { InstrumentSelect } from "../../components/InstrumentSelect";
import { Checkbox } from "@/components/ui/checkbox";
import { Pill } from "../../components/status";
import { adoptReportedBreak, isReportedBreak, reportedBreakLabel } from "../../reported";
import { adoptBreak, dismissBreak, errorText, eventCount, type ReconBreak } from "../../recon";
import type { Account, Portfolio } from "../../api/types";

export const OPEN_BREAKS = "/admin/recon-breaks?status=open";

/** Open breaks, refetched every 30s so the nav badge stays current. */
export function useOpenBreaks(enabled = true): ReconBreak[] {
  const q = useQuery<ReconBreak[]>({
    queryKey: [OPEN_BREAKS],
    queryFn: () => api.get<ReconBreak[]>(OPEN_BREAKS),
    enabled,
    refetchInterval: 30_000,
  });
  return q.data ?? [];
}

const RECONCILED = "Reconciled";
const sourceLabel = (b: ReconBreak) => (isReportedBreak(b) ? reportedBreakLabel : RECONCILED);
const fillOf = (b: ReconBreak) => (b.reported_fill ?? {}) as Record<string, unknown>;
const venueOrder = (b: ReconBreak) => {
  const fill = fillOf(b);
  return isReportedBreak(b)
    ? `${String(fill.symbol ?? "?")} ${String(fill.side ?? "")} ${String(fill.qty ?? "")} @ ${String(fill.price ?? "")} (${String(fill.exec_id ?? "")})`
    : b.venue_order_id ?? "";
};
// Unparseable or conflicting fills cannot be adopted (422); dismiss only.
const dismissOnly = (b: ReconBreak) => isReportedBreak(b) && (b.kind === "INVALID_FILL" || b.kind === "CONFLICTING_DUPLICATE");

export function BreaksPage() {
  const breaks = useOpenBreaks();
  const portfolios = useList<Portfolio>("/admin/portfolios").data ?? [];
  const accounts = useList<Account>("/admin/accounts").data ?? [];
  const accountCode = (id: string) => accounts.find((a) => a.id === id)?.code ?? id.slice(0, 8);
  const [adopting, setAdopting] = useState<ReconBreak | null>(null);
  const [error, setError] = useState<string | null>(null);
  // 422 (fix the cause) and 409 (it changed or closed) say why in the body.
  const dismiss = useApiMutation((b: ReconBreak) => dismissBreak(api.post, b.id), { invalidate: [OPEN_BREAKS], success: "Break dismissed" });

  const connection = (b: ReconBreak) => (isReportedBreak(b) ? String(fillOf(b).venue ?? "—") : b.broker_connection_code ?? "");
  const account = (b: ReconBreak) => (isReportedBreak(b) ? String(fillOf(b).account_ref ?? "—") : accountCode(b.account_id ?? ""));
  const columns: ListColumn<ReconBreak>[] = [
    {
      id: "source", label: "Source", value: sourceLabel, filter: "list",
      cell: (b) => (
        <>
          {isReportedBreak(b) ? <Pill tone="warn">{reportedBreakLabel}</Pill> : <Pill>{RECONCILED}</Pill>}
          {isReportedBreak(b) && b.strategy_code && <span className="ml-2 text-xs text-muted-foreground">{b.strategy_code}</span>}
        </>
      ),
    },
    { id: "connection", label: "Connection", value: connection, filter: "list" },
    { id: "account", label: "Account", value: account, filter: "list" },
    { id: "order", label: "Venue order", value: venueOrder, filter: "text", cell: (b) => <span className="font-mono text-xs">{venueOrder(b)}</span> },
    { id: "kind", label: "Kind", value: (b) => b.kind, filter: "list" },
    { id: "events", label: "Events", value: (b) => eventCount(b.events), filter: "range", align: "right" },
    { id: "created", label: "Created", value: (b) => b.created_at, cell: (b) => new Date(b.created_at).toLocaleString() },
  ];
  const actions: RowAction<ReconBreak>[] = [
    { label: "Adopt", hidden: dismissOnly, onSelect: (b) => { setError(null); setAdopting(b); } },
    {
      label: "Dismiss",
      destructive: true,
      disabled: () => dismiss.isPending,
      confirm: { title: () => "Dismiss this break?", description: () => "Its fills will not be booked. This cannot be undone.", confirmLabel: "Dismiss" },
      onSelect: (b) => { setError(null); dismiss.mutate(b, { onError: (e) => setError(errorText(e)) }); },
    },
  ];

  return (
    <div className="flex flex-col gap-3">
      {error && <p role="alert" className="text-xs text-sell">{error}</p>}
      <ListView
        id="admin-breaks"
        rows={breaks}
        columns={columns}
        rowKey={(b) => b.id}
        noun={{ one: "open break", many: "open breaks" }}
        search={(b) => `${connection(b)} ${account(b)} ${venueOrder(b)} ${b.kind} ${b.strategy_code ?? ""}`}
        searchPlaceholder="Search breaks…"
        initialSort={{ id: "created", dir: "desc" }}
        actions={actions}
        onRowClick={(b) => { if (!dismissOnly(b)) { setError(null); setAdopting(b); } }}
        empty="No open breaks."
      />
      {adopting && <AdoptDialog key={adopting.id} row={adopting} portfolios={portfolios} onClose={() => setAdopting(null)} />}
    </div>
  );
}

function AdoptDialog({ row, portfolios, onClose }: { row: ReconBreak; portfolios: Portfolio[]; onClose: () => void }) {
  const [portfolio, setPortfolio] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const reported = isReportedBreak(row);
  const [instrument, setInstrument] = useState<string | null>(null);
  const [mapSymbol, setMapSymbol] = useState(true);
  const adopt = useApiMutation(
    () =>
      reported
        ? adoptReportedBreak(api.post, row.id, { instrument_id: instrument!, map_symbol: mapSymbol, ...(portfolio ? { portfolio_id: portfolio } : {}) })
        : adoptBreak(api.post, row.id, portfolio!),
    { invalidate: [OPEN_BREAKS], success: "Break adopted", onDone: onClose },
  );
  const ready = reported ? !!instrument : !!portfolio;

  return (
    <Modal
      open
      onClose={onClose}
      title="Adopt this break"
      description={`${row.kind}: ${venueOrder(row)}`}
      footer={<>
        <Button variant="outline" onClick={onClose}>Cancel</Button>
        <Button disabled={!ready || adopt.isPending} onClick={() => { setError(null); adopt.mutate(undefined, { onError: (e) => setError(errorText(e)) }); }}>
          {adopt.isPending ? <Spinner /> : "Adopt"}
        </Button>
      </>}
    >
      <div className="flex flex-col gap-3">
        {reported && (
          <>
            <InstrumentSelect label="Instrument" value={instrument} onChange={(v) => { setInstrument(v); setError(null); }} placeholder="Instrument" apiGet={api.get} />
            <label className="flex items-center gap-2 text-sm">
              <Checkbox checked={mapSymbol} onCheckedChange={(on) => setMapSymbol(on === true)} /> map symbol
            </label>
          </>
        )}
        <Select
          label={reported ? "Book" : "Adopt into book"}
          data={portfolios.map((p) => ({ value: p.id, label: p.code }))}
          value={portfolio}
          onChange={(v) => { setPortfolio(v); setError(null); }}
          placeholder={reported ? "Book (default: strategy's)" : "Adopt into book"}
        />
        {error && <p role="alert" className="text-xs text-sell">{error}</p>}
      </div>
    </Modal>
  );
}
