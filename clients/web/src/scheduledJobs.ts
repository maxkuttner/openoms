// Pure helpers for the scheduled-jobs table.
import type { ScheduledJob } from "./api/jobs.ts";
import { fmtLocal } from "./tradeTimes.ts";

type Tone = "buy" | "sell" | "warn" | "muted";

/** Stale first, then failed, then by name. */
export function sortJobs(jobs: ScheduledJob[]): ScheduledJob[] {
  const rank = (j: ScheduledJob) => (j.stale ? 0 : j.status === "failed" ? 1 : 2);
  return [...jobs].sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name));
}

/** Tone of a pass or run status; anything unknown is muted. */
export function statusTone(status: string): Tone {
  if (status === "failed") return "sell";
  if (status === "running") return "warn";
  return status === "ok" ? "buy" : "muted";
}

export function jobTone(job: ScheduledJob): Tone {
  if (job.stale || job.status === "failed") return "sell";
  if (job.status === "running") return "warn";
  return job.status === "ok" ? "buy" : "muted";
}

const GRACE_MS = 10_000;
const DAILY_GRACE_MS = 60_000;

/** Late by more than a small grace shows "overdue". The red state comes from `stale`. */
export function nextRunLabel(job: ScheduledJob, now: Date, fmt: (iso: string) => string = fmtLocal): string {
  if (job.next_expected_at === null) return "on event";
  const late = now.getTime() - new Date(job.next_expected_at).getTime();
  const grace = job.schedule.startsWith("daily") ? DAILY_GRACE_MS : GRACE_MS;
  const overdue = late > grace;
  return overdue ? `overdue since ${fmt(job.next_expected_at)}` : fmt(job.next_expected_at);
}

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

export const staleCount = (jobs: ScheduledJob[]): number => jobs.filter((j) => j.stale).length;
