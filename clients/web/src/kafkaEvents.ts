// Pure helpers for the Kafka tab of the Events page.
import type { KafkaEndpoint, TopicHealth } from "./api/kafkaEvents.ts";

export type KafkaFilters = { topic: string; key: string; q: string; preset: string; limit: number };

/** Query string for the list call. Empty values and `topic=all` are left out. */
export function buildQuery(f: { topic?: string; key?: string; q?: string; since?: string; limit?: number }): string {
  const p = new URLSearchParams();
  if (f.topic && f.topic !== "all") p.set("topic", f.topic);
  if (f.key?.trim()) p.set("key", f.key.trim());
  if (f.q?.trim()) p.set("q", f.q.trim());
  if (f.since) p.set("since", f.since);
  if (f.limit) p.set("limit", String(f.limit));
  return p.toString();
}

/** Query string for the filters. The preset is turned into a time at `now`. */
export function queryFor(f: KafkaFilters, now: Date): string {
  return buildQuery({ ...f, since: sinceFromPreset(f.preset, now) });
}

export const SINCE_PRESETS = [
  { value: "any", label: "Any time", ms: 0 },
  { value: "15m", label: "Last 15 minutes", ms: 15 * 60_000 },
  { value: "1h", label: "Last hour", ms: 60 * 60_000 },
  { value: "24h", label: "Last 24 hours", ms: 24 * 60 * 60_000 },
];

/** RFC 3339 time for a preset. `any` gives no time. */
export function sinceFromPreset(preset: string, now: Date): string | undefined {
  const p = SINCE_PRESETS.find((s) => s.value === preset);
  if (!p || p.ms === 0) return undefined;
  return new Date(now.getTime() - p.ms).toISOString();
}

/** One line of a payload. Long text is cut with an ellipsis. */
export function previewText(payload: unknown, max = 80): string {
  const s = typeof payload === "string" ? payload : (JSON.stringify(payload) ?? "");
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}

/** Payload for the side panel. JSON is indented, text stays as it is. */
export function prettyPayload(payload: unknown): string {
  if (typeof payload === "string") return payload;
  return JSON.stringify(payload, null, 2) ?? "";
}

/** One line for a topic error. The topic is empty when the whole read failed. */
export const topicErrorText = (e: { topic: string; error: string }) => (e.topic ? `${e.topic}: ${e.error}` : e.error);

export const rowKey = (m: { topic: string; partition: number; offset: number }) => `${m.topic}:${m.partition}:${m.offset}`;
export const pendingKey = (p: { topic: string; key: string }, i: number) => `${p.topic}:${p.key}:${i}`;

const dash = (v: unknown) => (v === undefined || v === null || v === "" ? "—" : String(v));

/** Label and value pairs for the endpoint panel. A missing value shows as a dash. */
export function endpointLines(e: KafkaEndpoint, fmt: (iso: string) => string = (s) => s): { label: string; value: string }[] {
  const time = (iso?: string | null) => (iso ? fmt(iso) : "—");
  return [
    { label: "Brokers", value: e.brokers?.length ? e.brokers.join(", ") : "—" },
    { label: "Client id", value: dash(e.client_id) },
    { label: "Security", value: dash(e.security) },
    { label: "Outbox backlog", value: dash(e.outbox?.pending) },
    { label: "Last send", value: time(e.outbox?.last_send_at) },
    { label: "Last error", value: e.outbox?.last_error ? `${e.outbox.last_error} (${time(e.outbox.last_error_at)})` : "—" },
  ];
}

/** `oms.fills  3 partitions  low 0 / high 1204` */
export function topicLine(t: TopicHealth): string {
  const n = t.partitions.length;
  const low = t.partitions.reduce((a, p) => a + p.low, 0);
  const high = t.partitions.reduce((a, p) => a + p.high, 0);
  return `${t.topic}  ${n} ${n === 1 ? "partition" : "partitions"}  low ${low} / high ${high}`;
}

export type StatusTone = "muted" | "buy" | "sell";

export function statusLabel(e: Pick<KafkaEndpoint, "configured" | "reachable">): { tone: StatusTone; text: string } {
  if (!e.configured) return { tone: "muted", text: "Not configured" };
  if (!e.reachable) return { tone: "sell", text: "Unreachable" };
  return { tone: "buy", text: "Connected" };
}
