// Pure helpers for the scheduled-jobs table.
import type { ScheduledJob } from "./api/jobs.ts";
import { fmtLocal } from "./tradeTimes.ts";

type Tone = "buy" | "sell" | "warn" | "muted";

/** Tone of a pass or run status; anything unknown is muted. */
export function statusTone(status: string): Tone {
  if (status === "failed") return "sell";
  if (status === "running") return "warn";
  return status === "ok" ? "buy" : "muted";
}

const GRACE_MS = 10_000;
const DAILY_GRACE_MS = 60_000;

export function durationLabel(ms: number | null): string {
  if (ms === null) return "—";
  if (ms < 1000) return `${ms} ms`;
  if (ms < 60000) return `${(ms / 1000).toFixed(1)} s`;
  const s = Math.round(ms / 1000);
  return `${Math.floor(s / 60)} min ${s % 60} s`;
}

export function idleLabel(n: number): string {
  if (n === 0) return "";
  return n === 1 ? "1 idle pass before" : `${n} idle passes before`;
}

/** One status for the list: stale beats what the last pass said. */
export function jobStatus(job: Pick<ScheduledJob, "stale" | "status">): "stale" | "running" | "ok" | "failed" | "never run" {
  if (job.stale) return "stale";
  return job.status === "unknown" ? "never run" : job.status;
}

/** Stale, failed, running, ok, never run: the default order of the list. */
export const statusRank = (s: ReturnType<typeof jobStatus>): number => ["stale", "failed", "running", "ok", "never run"].indexOf(s);

const span = (ms: number): string => {
  const s = Math.round(Math.abs(ms) / 1000);
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.round(s / 60)} min`;
  if (s < 86400) return `${Math.round(s / 3600)} h`;
  return `${Math.round(s / 86400)} d`;
};

/** "3 min ago"; "just now" under 5 s. */
export function agoLabel(iso: string | null | undefined, now: Date): string {
  if (!iso) return "never";
  const ms = now.getTime() - new Date(iso).getTime();
  return ms < 5000 ? "just now" : `${span(ms)} ago`;
}

/** "in 25 s", "overdue 2 min", "on event". */
export function dueLabel(job: Pick<ScheduledJob, "next_expected_at" | "schedule">, now: Date): string {
  if (job.next_expected_at === null) return "on event";
  const ms = new Date(job.next_expected_at).getTime() - now.getTime();
  const grace = job.schedule.startsWith("daily") ? DAILY_GRACE_MS : GRACE_MS;
  if (ms < -grace) return `overdue ${span(ms)}`;
  return ms <= 0 ? "now" : `in ${span(ms)}`;
}
