import { useState, type ReactNode } from "react";
import { RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Sheet, SheetContent, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebounced } from "@/lib/useDebounced";
import { ApiError } from "../api/client";
import { useKafkaEndpoint, useKafkaEvents, type KafkaHeader } from "../api/kafkaEvents";
import { Section } from "../components/common";
import { Select } from "../components/form";
import { Pill } from "../components/status";
import { SINCE_PRESETS, endpointLines, pendingKey, prettyPayload, previewText, rowKey, sinceFromPreset, statusLabel, topicLine } from "../kafkaEvents";
import { fmtLocal } from "../tradeTimes";

const muted = (text: string) => <p className="text-sm text-muted-foreground">{text}</p>;
const isForbidden = (e: unknown) => e instanceof ApiError && e.status === 403;

type Selected = { title: string; headers: KafkaHeader[]; payload: unknown; truncated: boolean };

/** Messages on the OMS Kafka topics, the endpoint health and the rows not sent yet. */
export function KafkaEvents({ tabs }: { tabs: ReactNode }) {
  const [topic, setTopic] = useState("all");
  const [key, setKey] = useState("");
  const [q, setQ] = useState("");
  const [preset, setPreset] = useState("any");
  const [selected, setSelected] = useState<Selected | null>(null);
  const dKey = useDebounced(key, 300);
  const dQ = useDebounced(q, 300);
  // The window moves only when a filter changes or on refresh.
  const [anchor, setAnchor] = useState(() => new Date());
  const since = sinceFromPreset(preset, anchor);

  const endpoint = useKafkaEndpoint();
  const list = useKafkaEvents({ topic, key: dKey, q: dQ, since: since ?? "", limit: 200 });
  const refresh = () => {
    setAnchor(new Date());
    void endpoint.refetch();
    void list.refetch();
  };

  const toolbarTop = <div className="flex flex-wrap items-center gap-2">{tabs}</div>;
  if (isForbidden(endpoint.error) || isForbidden(list.error)) {
    return <div className="flex flex-col gap-3">{toolbarTop}{muted("Admin only")}</div>;
  }

  const ep = endpoint.data;
  const data = list.data;
  const topics = ep?.topics ?? [];
  const configured = ep ? ep.configured : data?.configured !== false;
  const status = ep ? statusLabel({ configured: ep.configured, reachable: ep.reachable }) : null;

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        {tabs}
        <Button size="sm" variant="outline" className="ml-auto h-8" onClick={refresh} disabled={list.isFetching}>
          <RefreshCw className="size-3.5" /> Refresh
        </Button>
      </div>

      <Section title={<>Kafka endpoint {status && <Pill tone={status.tone}>{status.text}</Pill>}</>}>
        {endpoint.isError ? <p className="text-sm text-sell">Could not load the Kafka endpoint.</p>
          : !ep ? muted("Loading…")
          : !ep.configured ? muted(`Kafka is not configured${ep.reason ? `: ${ep.reason}` : "."}`) : (
          <>
            {ep.reachable === false && <p className="text-sm text-sell">{ep.error ?? "Kafka is not reachable."}</p>}
            <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1 text-sm">
              {endpointLines(ep, fmtLocal).map((l) => (
                <div key={l.label} className="contents">
                  <dt className="text-muted-foreground">{l.label}</dt>
                  <dd className="num break-all">{l.value}</dd>
                </div>
              ))}
            </dl>
            <ul className="flex flex-col gap-1 text-sm">
              {topics.map((t) => (
                <li key={t.topic}>
                  <span className="font-mono whitespace-pre">{topicLine(t)}</span>
                  {t.error && <span className="ml-2 text-sell">{t.error}</span>}
                </li>
              ))}
            </ul>
          </>
        )}
      </Section>

      {configured && (
        <>
          <div className="flex flex-wrap items-center gap-2">
            <div className="w-56">
              <Select
                data={[{ value: "all", label: "All topics" }, ...topics.map((t) => ({ value: t.topic, label: t.topic }))]}
                value={topic}
                onChange={(v) => setTopic(v ?? "all")}
              />
            </div>
            <Input aria-label="Filter by key" placeholder="Key" value={key} onChange={(e) => setKey(e.currentTarget.value)} className="h-8 w-44" />
            <Input aria-label="Search payload" placeholder="Search text…" value={q} onChange={(e) => setQ(e.currentTarget.value)} className="h-8 w-56" />
            <div className="w-44">
              <Select
                data={SINCE_PRESETS.map((s) => ({ value: s.value, label: s.label }))}
                value={preset}
                onChange={(v) => { setPreset(v ?? "any"); setAnchor(new Date()); }}
              />
            </div>
          </div>

          {list.isError && <p className="text-sm text-sell">Could not load Kafka messages.</p>}
          {data?.errors.map((e) => <p key={e.topic} className="text-sm text-sell">{e.topic}: {e.error}</p>)}
          {data?.window_capped && muted("Only the newest messages of each partition were read.")}

          {data && (data.pending.length > 0 || data.pending_total > 0) && (
            <Section title={<>Pending (not sent yet) <Pill tone="warn">{data.pending_total}</Pill></>} className="p-0 [&>div]:gap-0 [&>h2]:m-4">
              <Table>
                <TableHeader><TableRow><TableHead>Queued</TableHead><TableHead>Topic</TableHead><TableHead>Key</TableHead><TableHead>Payload</TableHead></TableRow></TableHeader>
                <TableBody>
                  {data.pending.map((p, i) => (
                    <TableRow key={pendingKey(p, i)} className="cursor-pointer" onClick={() => setSelected({ title: `Pending · ${p.topic}`, headers: [], payload: p.payload, truncated: p.truncated })}>
                      <TableCell className="num whitespace-nowrap text-muted-foreground">{p.queued_since ? fmtLocal(p.queued_since) : "—"}</TableCell>
                      <TableCell><Pill tone="warn" className="font-mono">{p.topic}</Pill></TableCell>
                      <TableCell className="font-mono text-xs">{p.key}</TableCell>
                      <TableCell className="max-w-md truncate font-mono text-xs text-muted-foreground">{previewText(p.payload)}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
              {data.pending_total > data.pending.length && <p className="p-4 text-xs text-muted-foreground">Showing {data.pending.length} of {data.pending_total}.</p>}
            </Section>
          )}

          <Section className="p-0">
            <Table>
              <TableHeader><TableRow><TableHead>Time</TableHead><TableHead>Topic</TableHead><TableHead>Key</TableHead><TableHead>Partition / offset</TableHead><TableHead>Payload</TableHead></TableRow></TableHeader>
              <TableBody>
                {(data?.messages ?? []).map((m) => (
                  <TableRow key={rowKey(m)} className="cursor-pointer" onClick={() => setSelected({ title: `${m.topic} · ${m.partition}/${m.offset}`, headers: m.headers, payload: m.payload, truncated: m.truncated })}>
                    <TableCell className="num whitespace-nowrap text-muted-foreground">{m.timestamp ? fmtLocal(m.timestamp) : "—"}</TableCell>
                    <TableCell><Pill tone="warn" className="font-mono">{m.topic}</Pill></TableCell>
                    <TableCell className="font-mono text-xs">{m.key ?? "—"}</TableCell>
                    <TableCell className="num text-muted-foreground">{m.partition} / {m.offset}</TableCell>
                    <TableCell className="max-w-md truncate font-mono text-xs text-muted-foreground">{previewText(m.payload)}</TableCell>
                  </TableRow>
                ))}
                {data && data.messages.length === 0 && <TableRow><TableCell colSpan={5} className="text-center text-muted-foreground">No messages.</TableCell></TableRow>}
                {!data && !list.isError && <TableRow><TableCell colSpan={5} className="text-center text-muted-foreground">Loading…</TableCell></TableRow>}
              </TableBody>
            </Table>
          </Section>
        </>
      )}

      <Sheet open={selected !== null} onOpenChange={(o) => { if (!o) setSelected(null); }}>
        <SheetContent className="w-full overflow-y-auto sm:max-w-2xl">
          <SheetHeader><SheetTitle>{selected?.title}</SheetTitle></SheetHeader>
          {selected && (
            <div className="flex flex-col gap-3 px-4 pb-4">
              {selected.truncated && <p className="text-sm text-warn">The payload was cut by the server.</p>}
              {selected.headers.length > 0 && (
                <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1 text-sm">
                  {selected.headers.map((h, i) => (
                    <div key={`${h.key}-${i}`} className="contents"><dt className="text-muted-foreground">{h.key}</dt><dd className="font-mono break-all">{h.value}</dd></div>
                  ))}
                </dl>
              )}
              <pre className="overflow-x-auto rounded-md border bg-muted p-3 font-mono text-xs whitespace-pre-wrap break-all">{prettyPayload(selected.payload)}</pre>
            </div>
          )}
        </SheetContent>
      </Sheet>
    </div>
  );
}
