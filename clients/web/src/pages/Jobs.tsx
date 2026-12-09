import { useState } from "react";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { ApiError } from "../api/client";
import { JOB_KIND_LABEL, JOB_STATUS_TONE, formatDuration, summarize, useJobs, useScheduledJobs, useScheduledRuns } from "../api/jobs";
import { Section } from "../components/common";
import { Pill } from "../components/status";
import { durationLabel, idleLabel, nextRunLabel, sortJobs, staleCount, statusTone } from "../scheduledJobs";
import { fmtLocal } from "../tradeTimes";

const muted = (text: string) => <p className="text-sm text-muted-foreground">{text}</p>;

/** Scheduled jobs with their stored runs, and the one-off jobs. */
export function JobsPage() {
  const scheduled = useScheduledJobs();
  const [selected, setSelected] = useState("");
  const jobs = sortJobs(scheduled.data?.jobs ?? []);
  const current = jobs.some((j) => j.name === selected) ? selected : jobs[0]?.name ?? "";
  const runs = useScheduledRuns(current);
  const now = new Date();
  const forbidden = scheduled.error instanceof ApiError && scheduled.error.status === 403;
  const stale = staleCount(jobs);

  if (forbidden) return muted("Admin only");

  return (
    <div className="flex flex-col gap-3">
      <Section title={<>Scheduled jobs {stale > 0 && <Pill tone="sell">{stale} stale</Pill>}</>} className="p-0 [&>div]:gap-0 [&>h2]:m-4">
        {scheduled.isError ? <p className="p-4 text-sm text-sell">Could not load scheduled jobs.</p>
          : scheduled.isLoading ? <p className="p-4 text-sm text-muted-foreground">Loading…</p>
          : jobs.length === 0 ? <p className="p-4 text-sm text-muted-foreground">No scheduled jobs registered</p> : (
          <Table>
            <TableHeader>
              <TableRow><TableHead>Job</TableHead><TableHead>Schedule</TableHead><TableHead>Last run</TableHead><TableHead>Next run</TableHead><TableHead>Status</TableHead><TableHead>Stale</TableHead></TableRow>
            </TableHeader>
            <TableBody>
              {jobs.map((j) => (
                <TableRow key={j.name} className={cn("cursor-pointer", j.name === current && "bg-accent")} onClick={() => setSelected(j.name)}>
                  <TableCell>
                    <button type="button" className="font-medium">{j.name}</button>
                    <div className="text-xs text-muted-foreground">{j.description}</div>
                  </TableCell>
                  <TableCell className="num text-muted-foreground">{j.schedule}</TableCell>
                  <TableCell className="num">{j.last_run ? fmtLocal(j.last_run.finished_at) : "—"}</TableCell>
                  <TableCell className={cn("num", j.stale && "text-sell")}>{nextRunLabel(j, now)}</TableCell>
                  <TableCell><Pill tone={statusTone(j.status)}>{j.status}</Pill></TableCell>
                  <TableCell>{j.stale && <Pill tone="sell">stale</Pill>}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </Section>
      {jobs.length > 0 && (
        <Section title={`Runs — ${current}`}>
          {runs.isError ? <p className="text-sm text-sell">Could not load runs.</p>
            : !runs.data ? muted("Loading…")
            : runs.data.length === 0 ? muted("No runs recorded.") : (
            <Table>
              <TableBody>
                {runs.data.map((r, i) => (
                  <TableRow key={`${r.started_at}-${i}`}>
                    <TableCell className="num text-muted-foreground">{fmtLocal(r.started_at)}</TableCell>
                    <TableCell><Pill tone={statusTone(r.status)}>{r.status}</Pill></TableCell>
                    <TableCell className="num">{durationLabel(r.duration_ms)}</TableCell>
                    <TableCell className="text-muted-foreground">{r.note}</TableCell>
                    <TableCell className="text-muted-foreground">{idleLabel(r.skipped_passes)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </Section>
      )}
      <OneOffJobs />
    </div>
  );
}

function OneOffJobs() {
  const { jobs } = useJobs();
  return (
    <Section title="One-off jobs" className="p-0 [&>div]:gap-0 [&>h2]:m-4">
      {jobs.length === 0 ? <p className="p-4 text-sm text-muted-foreground">No one-off jobs yet.</p> : (
        <Table>
          <TableHeader>
            <TableRow><TableHead>Job</TableHead><TableHead>Started by</TableHead><TableHead>Status</TableHead><TableHead>Started</TableHead><TableHead>Duration</TableHead></TableRow>
          </TableHeader>
          <TableBody>
            {jobs.map((j) => (
              <TableRow key={j.id}>
                <TableCell>
                  <span className="font-medium">{JOB_KIND_LABEL[j.kind] ?? j.kind}{j.subject ? ` · ${j.subject}` : ""}</span>
                  <div className="text-xs text-muted-foreground">{summarize(j)}</div>
                </TableCell>
                <TableCell className="text-muted-foreground">{j.started_by}</TableCell>
                <TableCell><Pill tone={JOB_STATUS_TONE[j.status]}>{j.status}</Pill></TableCell>
                <TableCell className="num">{j.started_at ? fmtLocal(j.started_at) : "—"}</TableCell>
                <TableCell className="num">{formatDuration(j) || "—"}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
    </Section>
  );
}
