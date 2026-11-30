import { useEffect, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { ChevronLeft, ChevronRight, Info, Power } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { Spinner } from "../../components/common";
import { Drawer } from "../../components/overlay";
import { Pill } from "../../components/status";
import { api, ApiError } from "../../api/client";
import { useSaveVenueSources, useVenueCheck, useVenueSources } from "../../api/hooks";
import { StreamHealthStrip } from "../../components/StreamHealthStrip";
import { CredentialsPanel } from "../../components/CredentialsPanel";
import type { FeedConnectionSummary, SourceStatus, VenueProduct, VenueSources } from "../../api/types";
import {
  changeSummary,
  coverText,
  dimmed,
  isNew,
  moveProduct,
  pricesNow,
  rowWarnings,
  saveBody,
  savedState,
  sourceName,
  STATUS_TEXT,
  toggleProduct,
  winner,
  withDisabled,
  type Edits,
  type RowEdit,
  type WarningTone,
} from "../../venueSources";

// Status dot colours: live green, delayed amber, down red, stopped red with a
// ring (and the chip's text emphasised); the dim ones cannot price until set up.
const DOT: Record<SourceStatus, string> = {
  live: "bg-buy",
  delayed: "bg-warn",
  down: "bg-sell",
  stopped: "bg-sell ring-2 ring-sell/40",
  off: "bg-muted-foreground",
  not_set_up: "bg-muted-foreground",
  not_subscribed: "bg-muted-foreground",
  different_market: "bg-muted-foreground",
};

const WARN_TEXT: Record<WarningTone, string> = { muted: "text-muted-foreground", warn: "text-warn", sell: "text-sell" };

/** The row's edit, when its order still names exactly the row's products; else the saved state. */
function editOf(row: VenueSources, edits: Edits): RowEdit {
  const e = edits[row.venue];
  const codes = row.products.map((p) => p.code);
  if (e && e.order.length === codes.length && codes.every((c) => e.order.includes(c))) {
    return { order: e.order, disabled: e.disabled.filter((c) => codes.includes(c)) };
  }
  return savedState(row);
}

const statusOf = (p: VenueProduct) => (p.enabled ? STATUS_TEXT[p.status] : "disabled");

function Chip({ row, p, rank, active, selected, first, last, onPick, onMove, onToggle }: {
  row: VenueSources; p: VenueProduct; rank: number; active: boolean; selected: boolean; first: boolean; last: boolean;
  onPick: () => void; onMove: (dir: -1 | 1) => void; onToggle: () => void;
}) {
  const name = sourceName(p.code, p.provider);
  const stopped = p.status === "stopped";
  return (
    <div
      className={cn(
        "flex min-h-[52px] items-center gap-2 rounded-md border bg-background px-2 py-1.5",
        dimmed(p) && "border-dashed opacity-75",
        stopped && "border-sell/60",
        selected && "border-primary",
      )}
    >
      <span
        className={cn(
          "inline-flex size-5 items-center justify-center rounded-full text-[11px] font-bold",
          active ? "bg-primary text-primary-foreground" : "bg-accent text-muted-foreground",
        )}
        title={active ? "Prices this venue" : undefined}
      >
        {rank}
      </span>
      <button type="button" onClick={onPick} className="flex flex-col items-start text-left" aria-pressed={selected}>
        <span className="text-sm font-medium">{p.label}</span>
        <span className={cn("flex items-center gap-1.5 text-xs text-muted-foreground", stopped && "font-semibold text-sell")}>
          <span className={cn("size-2 rounded-full", DOT[p.status])} aria-hidden="true" />
          {statusOf(p)} · {coverText(row, p)}
        </span>
        {isNew(p) && !p.enabled && <span className="text-[11px] text-warn">new — turn on to use it</span>}
      </button>
      <span className="ml-1 flex gap-0.5">
        <Button
          size="icon-xs"
          variant="ghost"
          aria-label={`Turn ${name} ${p.enabled ? "off" : "on"}`}
          aria-pressed={p.enabled}
          title={p.enabled ? "Turn off" : "Turn on"}
          className={cn(p.enabled ? "text-buy" : "text-muted-foreground")}
          onClick={onToggle}
        >
          <Power />
        </Button>
        <Button size="icon-xs" variant="ghost" aria-label={`Move ${name} up`} disabled={first} onClick={() => onMove(-1)}>
          <ChevronLeft />
        </Button>
        <Button size="icon-xs" variant="ghost" aria-label={`Move ${name} down`} disabled={last} onClick={() => onMove(1)}>
          <ChevronRight />
        </Button>
      </span>
    </div>
  );
}

function Details({ row, order, p, onConnection, onToggle }: {
  row: VenueSources; order: string[]; p: VenueProduct; onConnection: () => void; onToggle: () => void;
}) {
  const action = p.status === "not_set_up" ? "Add API key" : p.status === "different_market" ? null : "Edit connection";
  return (
    <section aria-label="Source details" className="flex flex-col gap-4 rounded-md border bg-card p-4">
      <div className="flex items-center gap-2">
        <span className={cn("size-2.5 rounded-full", DOT[p.status])} aria-hidden="true" />
        <h2 className="text-sm font-semibold">{p.label}</h2>
        <span className="text-xs text-muted-foreground">in {row.label}</span>
      </div>
      <dl className="grid grid-cols-2 gap-3 text-sm">
        <div><dt className="text-xs text-muted-foreground">Status</dt><dd>{statusOf(p)}</dd></div>
        <div><dt className="text-xs text-muted-foreground">Rank</dt><dd>{order.indexOf(p.code) + 1} of {order.length}</dd></div>
        <div>
          <dt className="text-xs text-muted-foreground">Covers</dt>
          <dd>
            {row.exclusive
              ? `all ${row.listings.toLocaleString()} listings (its own)`
              : `${p.covers.toLocaleString()} of ${row.listings.toLocaleString()}`}
          </dd>
        </div>
        <div><dt className="text-xs text-muted-foreground">Prices now</dt><dd>{pricesNow(row, order, p)}</dd></div>
      </dl>
      <div className="text-xs text-muted-foreground">Provider: {p.provider}</div>
      {isNew(p) && !p.enabled && <p className="text-sm text-warn">New — not in this venue's order yet. Turn it on to use it.</p>}
      {p.note && <p className="text-sm text-muted-foreground">{p.note}</p>}
      <div className="flex flex-wrap gap-2">
        <Button size="sm" variant={p.enabled ? "secondary" : "default"} onClick={onToggle}>{p.enabled ? "Turn off" : "Turn on"}</Button>
        {action && <Button size="sm" variant="secondary" onClick={onConnection}>{action}</Button>}
      </div>
    </section>
  );
}

/** "ESZ6", or "ESZ6@XCME" for a symbol listed on several venues. */
function parseQuery(q: string): { symbol: string; venue: string | null } {
  const [symbol = "", venue = ""] = q.trim().split("@");
  return { symbol: symbol.trim(), venue: venue.trim() ? venue.trim().toUpperCase() : null };
}

type Trace = { text: string; className?: string }[];

function CheckInstrument({ rows }: { rows: VenueSources[] }) {
  const [query, setQuery] = useState("");
  const [debounced, setDebounced] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setDebounced(query), 300);
    return () => clearTimeout(t);
  }, [query]);
  const { symbol, venue } = parseQuery(debounced);
  const check = useVenueCheck(symbol, venue);
  const muted = "text-muted-foreground";

  let trace: Trace = [];
  if (!symbol) trace = [{ text: "Type a symbol to see which source prices it.", className: muted }];
  else if (check.isLoading) trace = [{ text: "Checking…", className: muted }];
  else if (check.error) {
    const e = check.error;
    const text =
      e instanceof ApiError && e.status === 404 ? `${symbol} is not in the instrument catalog.`
      : e instanceof ApiError && e.status === 409 ? `${e.message} Type SYMBOL@VENUE to pick one.`
      : e instanceof Error ? e.message : String(e);
    trace = [{ text, className: muted }];
  } else if (check.data) {
    const d = check.data;
    const row = rows.find((r) => r.venue === d.listing.venue);
    trace = [
      { text: `${d.listing.symbol}@${row?.label ?? d.listing.venue}`, className: "font-mono font-semibold" },
      { text: "→", className: muted },
      d.winner
        ? { text: `${d.winner.label} (${STATUS_TEXT[d.winner.status]})`, className: "rounded bg-buy/15 px-2 py-0.5" }
        : { text: `no price: ${d.pricing?.no_price_reason ?? "no source set up"}`, className: "rounded bg-warn/15 px-2 py-0.5" },
    ];
    if (d.pricing?.price != null) {
      trace.push({ text: `${d.pricing.price} (${d.pricing.at_close ? "at close" : d.pricing.step}${d.pricing.delayed ? ", delayed" : ""})`, className: `num ${muted}` });
    }
    if (row?.exclusive) trace.push({ text: "only the exchange itself", className: muted });
    else if (d.backups.length) trace.push({ text: `backup relay: ${d.backups.map((b) => b.label).join(", ")}`, className: muted });
    else trace.push({ text: "⚠ no backup relay", className: "text-warn" });
    for (const s of d.skipped) trace.push({ text: `${s.label} skipped: ${s.reason}`, className: "text-muted-foreground/80" });
  }

  return (
    <div className="flex flex-col gap-2 border-t pt-4">
      <Label htmlFor="check-instrument">Check an instrument</Label>
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
        <Input
          id="check-instrument"
          className="sm:w-64"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="ESZ6, SAP, NESN, AAPL, BTCUSDT…"
        />
        <div role="status" className="flex flex-wrap items-center gap-2 text-xs">
          {trace.map((t, i) => <span key={i} className={t.className}>{t.text}</span>)}
        </div>
      </div>
    </div>
  );
}

// Market-data sources per venue — distinct from broker connections
// (execution). A venue is priced only by its own feed or a relay of exactly
// that venue's data; the first usable source in the venue's order wins and the
// next takes over when it is down. Feed connection credentials are managed in
// the table below.
export function DataFeedsPage() {
  const sources = useVenueSources();
  const rows = sources.data ?? [];
  const connections = useQuery<FeedConnectionSummary[]>({
    queryKey: ["/admin/feed-connections"],
    queryFn: () => api.get<FeedConnectionSummary[]>("/admin/feed-connections"),
  });
  const [selected, setSelected] = useState<FeedConnectionSummary | null>(null);
  const [edits, setEdits] = useState<Edits>({});
  // undefined: nothing picked yet (show the first venue's source); null: the picked chip went away.
  const [sel, setSel] = useState<string | null | undefined>(undefined);
  const connectionsRef = useRef<HTMLDivElement>(null);
  const save = useSaveVenueSources(() => setEdits({}));

  const saved: Edits = Object.fromEntries(rows.map((r) => [r.venue, savedState(r)]));
  const current: Edits = Object.fromEntries(rows.map((r) => [r.venue, editOf(r, edits)]));
  // Each row as edited: `enabled` follows the edited disabled set.
  const edited = new Map(rows.map((r) => [r.venue, withDisabled(r, current[r.venue].disabled)]));
  const changes = changeSummary(saved, current, rows);
  const dirtyRows = rows.filter((r) => changeSummary(saved, current, [r]).length > 0);

  const update = (row: VenueSources, f: (e: RowEdit) => RowEdit) =>
    setEdits((e) => ({ ...e, [row.venue]: f(editOf(row, e)) }));
  const move = (row: VenueSources, code: string, dir: -1 | 1) =>
    update(row, (e) => ({ ...e, order: moveProduct(e.order, code, dir) }));
  const toggle = (row: VenueSources, code: string) =>
    update(row, (e) => ({ ...e, disabled: toggleProduct(e.disabled, code) }));

  // The picked chip; before any pick, the source that prices the first venue.
  const [selVenue, selCode] = sel?.split(":") ?? [];
  const selRow = sel ? rows.find((r) => r.venue === selVenue && r.products.some((p) => p.code === selCode)) : undefined;
  useEffect(() => {
    // The picked chip disappeared (venue or product gone): clear the pick rather than jump elsewhere.
    if (sel && sources.data && !selRow) setSel(null);
  }, [sel, sources.data, selRow]);
  const baseRow = sel === undefined ? rows[0] : selRow;
  const detailRow = baseRow ? edited.get(baseRow.venue) : undefined;
  const detailOrder = detailRow ? current[detailRow.venue].order : [];
  const detailProduct = detailRow
    ? sel
      ? detailRow.products.find((p) => p.code === selCode)
      : winner(detailRow, detailOrder) ?? detailRow.products.find((p) => p.code === detailOrder[0])
    : undefined;

  const showConnections = () => connectionsRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
  // The feed connection a product uses, matched on code or provider; else scroll to the list.
  const openConnection = (p: VenueProduct) => {
    const names = [p.code, sourceName(p.code, p.provider).toUpperCase(), p.provider.toUpperCase()];
    const c = (connections.data ?? []).find((x) => names.includes(x.code.toUpperCase()) || names.includes(x.provider.toUpperCase()));
    if (c) setSelected(c);
    else showConnections();
  };

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="flex max-w-3xl flex-col gap-1">
          <h2 className="text-sm font-semibold">Data sources</h2>
          <p className="text-muted-foreground">
            Each venue's prices come from that venue: its own feed, or a source that relays exactly that venue's data.
            Another exchange's price is never used. Where several sources relay the same venue, the first wins and the
            next takes over when it is down. Use the arrows to reorder.
          </p>
        </div>
        <Button size="sm" variant="secondary" onClick={showConnections}>+ Connect a feed</Button>
      </div>

      {changes.length > 0 && (
        <div role="status" className="flex flex-col gap-2 rounded-md border border-primary/50 bg-primary/10 px-3 py-2 sm:flex-row sm:items-center">
          <Info className="size-4 shrink-0 text-primary" aria-hidden="true" />
          <span className="flex-1 text-sm">{changes.join(" · ")}</span>
          <div className="flex gap-2">
            <Button size="sm" variant="ghost" onClick={() => setEdits({})} disabled={save.isPending}>Discard</Button>
            <Button
              size="sm"
              disabled={save.isPending}
              onClick={() =>
                save.mutate(dirtyRows.map((r) => ({ venue: r.venue, body: saveBody(edited.get(r.venue)!, current[r.venue].order) })))
              }
            >
              Save
            </Button>
          </div>
        </div>
      )}

      {sources.error && <p className="text-sell">Failed to load data sources.</p>}
      {sources.isLoading ? (
        <Spinner />
      ) : (
        <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_320px]">
          <section aria-label="Source priority" className="flex flex-col gap-3 rounded-md border bg-card p-4">
            {rows.length === 0 && <p className="text-muted-foreground">No venues to price yet.</p>}
            {rows.map((r) => {
              const row = edited.get(r.venue)!;
              const order = current[row.venue].order;
              const win = winner(row, order);
              return (
                <div key={row.venue} className="flex flex-col gap-2 border-b pb-3 last:border-b-0 last:pb-0 md:flex-row md:gap-4">
                  <div className="flex w-full shrink-0 flex-col gap-0.5 md:w-48">
                    <div className="text-sm font-semibold">{row.label}</div>
                    <div className="text-xs text-muted-foreground">
                      {row.venue} · {row.listings.toLocaleString()} listings · {row.listings_held.toLocaleString()} held
                    </div>
                    {rowWarnings(row).map((w) => (
                      <div key={w.text} className={cn("text-xs", WARN_TEXT[w.tone])}>{w.text}</div>
                    ))}
                  </div>
                  <div className="flex flex-wrap gap-2">
                    {order.map((code, i) => {
                      const p = row.products.find((x) => x.code === code)!;
                      return (
                        <Chip
                          key={code}
                          row={row}
                          p={p}
                          rank={i + 1}
                          active={win?.code === code}
                          selected={detailRow?.venue === row.venue && detailProduct?.code === code}
                          first={i === 0}
                          last={i === order.length - 1}
                          onPick={() => setSel(`${row.venue}:${code}`)}
                          onMove={(dir) => move(row, code, dir)}
                          onToggle={() => toggle(row, code)}
                        />
                      );
                    })}
                  </div>
                </div>
              );
            })}
            <CheckInstrument rows={rows} />
          </section>
          {detailRow && detailProduct ? (
            <Details
              row={detailRow}
              order={detailOrder}
              p={detailProduct}
              onConnection={() => openConnection(detailProduct)}
              onToggle={() => toggle(detailRow, detailProduct.code)}
            />
          ) : (
            rows.length > 0 && (
              <section aria-label="Source details" className="rounded-md border bg-card p-4 text-sm text-muted-foreground">
                Pick a source to see its details.
              </section>
            )
          )}
        </div>
      )}

      <div ref={connectionsRef} className="flex scroll-mt-4 flex-col gap-2">
        <h2 className="text-sm font-semibold">Feed connections</h2>
        <p className="text-muted-foreground">Configure, test, and clear the API key each feed connection uses.</p>
        {connections.isLoading ? (
          <Spinner />
        ) : (
          <div className="rounded-md border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Code</TableHead>
                  <TableHead>Provider</TableHead>
                  <TableHead>Dataset</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead />
                </TableRow>
              </TableHeader>
              <TableBody>
                {(connections.data ?? []).map((row) => (
                  <TableRow key={row.code}>
                    <TableCell>{row.code}</TableCell>
                    <TableCell>{row.provider}</TableCell>
                    <TableCell>{row.dataset ?? <span className="text-muted-foreground">—</span>}</TableCell>
                    <TableCell><Pill tone={row.status === "ACTIVE" ? "buy" : "muted"}>{row.status}</Pill></TableCell>
                    <TableCell className="text-right">
                      <Button size="xs" variant="secondary" onClick={() => setSelected(row)}>Credentials</Button>
                    </TableCell>
                  </TableRow>
                ))}
                {(connections.data ?? []).length === 0 && (
                  <TableRow>
                    <TableCell colSpan={5} className="py-4 text-center text-muted-foreground">No feed connections yet.</TableCell>
                  </TableRow>
                )}
              </TableBody>
            </Table>
          </div>
        )}
      </div>

      <StreamHealthStrip kind="feed" title="Live data feeds" emptyText="No data feeds running in this process." />

      <Drawer open={!!selected} onClose={() => setSelected(null)} title={selected ? `Credentials — ${selected.code}` : ""} className="sm:max-w-md">
        {selected && <CredentialsPanel kind="feed" code={selected.code} providerCode={selected.provider} />}
      </Drawer>
    </div>
  );
}
