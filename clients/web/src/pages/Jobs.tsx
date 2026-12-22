import { useState } from "react";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { ApiError } from "../api/client";
import { JOB_KIND_LABEL, JOB_STATUS_TONE, formatDuration, summarize, useJobs, useScheduledJobs, useScheduledRuns, type JobRecord, type ScheduledJob } from "../api/jobs";
import { ListView, type ListColumn } from "../components/ListView";
import { Drawer } from "../components/overlay";
import { Pill } from "../components/status";
import { agoLabel, dueLabel, durationLabel, idleLabel, jobStatus, statusRank, statusTone } from "../scheduledJobs";
import { fmtLocal } from "../tradeTimes";

const STATUS_TONE = { stale: "sell", failed: "sell", running: "warn", ok: "buy", "never run": "muted" } as const;

/** The scheduled loops and the one-off jobs, each a list; a row opens its detail. */
export function JobsPage() {
  const scheduled = useScheduledJobs();
  const [tab, setTab] = useState<"scheduled" | "oneoff">("scheduled");
  const forbidden = scheduled.error instanceof ApiError && scheduled.error.status === 403;
  if (forbidden) return <p className="text-sm text-muted-foreground">Admin only</p>;
  const stale = (scheduled.data?.jobs ?? []).filter((j) => j.stale).length;
  return (
    <div className="flex flex-col gap-3">
      <Tabs value={tab} onValueChange={(v) => setTab(v as typeof tab)}>
        <TabsList>
          <TabsTrigger value="scheduled">Scheduled{stale > 0 && <Pill tone="sell" className="ml-1.5">{stale} stale</Pill>}</TabsTrigger>
          <TabsTrigger value="oneoff">One-off</TabsTrigger>
        </TabsList>
      </Tabs>
      {tab === "scheduled" ? <ScheduledJobs query={scheduled} /> : <OneOffJobs />}
    </div>
  );
}

function ScheduledJobs({ query }: { query: ReturnType<typeof useScheduledJobs> }) {
  const [open, setOpen] = useState<string | null>(null);
  const now = new Date();
  const columns: ListColumn<ScheduledJob>[] = [
    { id: "title", label: "Job", value: (j) => j.title, filter: "text", className: "font-medium" },
    { id: "last_run", label: "Last run", value: (j) => j.last_run?.finished_at ?? null, cell: (j) => <span title={j.last_run ? fmtLocal(j.last_run.finished_at) : undefined}>{agoLabel(j.last_run?.finished_at, now)}</span> },
    { id: "next_run", label: "Next run", value: (j) => j.next_expected_at, cell: (j) => <span className={j.stale ? "text-sell" : undefined} title={j.next_expected_at ? fmtLocal(j.next_expected_at) : undefined}>{dueLabel(j, now)}</span> },
    { id: "schedule", label: "Schedule", value: (j) => j.schedule, className: "text-muted-foreground", defaultHidden: true },
    { id: "status", label: "Status", value: (j) => jobStatus(j), sortValue: (j) => statusRank(jobStatus(j)), filter: "list", options: ["stale", "failed", "running", "ok", "never run"],
      cell: (j) => <Pill tone={STATUS_TONE[jobStatus(j)]}>{jobStatus(j)}</Pill> },
  ];
  const jobs = query.data?.jobs;
  const opened = jobs?.find((j) => j.name === open);
  return (
    <>
      <ListView
        id="jobs-scheduled"
        rows={jobs && [...jobs].sort((a, b) => a.title.localeCompare(b.title))}
        columns={columns}
        rowKey={(j) => j.name}
        noun={{ one: "job", many: "jobs" }}
        search={(j) => `${j.title} ${j.name}`}
        searchPlaceholder="Search jobs…"
        initialSort={{ id: "status" }}
        onRowClick={(j) => setOpen(j.name)}
        selected={(j) => j.name === open}
        loading={query.isLoading}
        error={query.error}
        empty="No scheduled jobs registered."
      />
      {opened && <ScheduledDetail job={opened} onClose={() => setOpen(null)} />}
    </>
  );
}

function Fact({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex flex-col gap-0.5">
      <span className="text-xs text-muted-foreground">{label}</span>
      <span className="text-sm">{children}</span>
    </div>
  );
}

function ScheduledDetail({ job, onClose }: { job: ScheduledJob; onClose: () => void }) {
  const runs = useScheduledRuns(job.name);
  const now = new Date();
  const status = jobStatus(job);
  return (
    <Drawer open onClose={onClose} title={job.title} className="w-full sm:max-w-xl">
      <div className="flex flex-col gap-4 px-4 pb-4">
        <p className="text-sm">{job.description}</p>
        <div className="grid grid-cols-2 gap-3">
          <Fact label="Status"><Pill tone={STATUS_TONE[status]}>{status}</Pill></Fact>
          <Fact label="Schedule">{job.schedule}</Fact>
          <Fact label="Last run">{job.last_run ? `${fmtLocal(job.last_run.finished_at)} (${agoLabel(job.last_run.finished_at, now)})` : "never"}</Fact>
          <Fact label="Next run">{job.next_expected_at ? `${fmtLocal(job.next_expected_at)} (${dueLabel(job, now)})` : "on event"}</Fact>
          <Fact label="Key"><span className="num">{job.name}</span></Fact>
          {job.passes_since_last_run > 0 && <Fact label="Since the last run">{idleLabel(job.passes_since_last_run).replace(" before", "")}</Fact>}
        </div>
        <h3 className="text-sm font-semibold">Runs</h3>
        {runs.isError ? <p className="text-sm text-sell">Could not load runs.</p>
          : !runs.data ? <p className="text-sm text-muted-foreground">Loading…</p>
          : runs.data.length === 0 ? <p className="text-sm text-muted-foreground">No runs recorded.</p> : (
          <div className="rounded-md border">
            <Table>
              <TableHeader>
                <TableRow><TableHead>Started</TableHead><TableHead>Status</TableHead><TableHead className="text-right">Duration</TableHead><TableHead>Note</TableHead></TableRow>
              </TableHeader>
              <TableBody>
                {runs.data.map((r, i) => (
                  <TableRow key={`${r.started_at}-${i}`}>
                    <TableCell className="num whitespace-nowrap">{fmtLocal(r.started_at)}</TableCell>
                    <TableCell><Pill tone={statusTone(r.status)}>{r.status}</Pill></TableCell>
                    <TableCell className="num text-right whitespace-nowrap">{durationLabel(r.duration_ms)}</TableCell>
                    <TableCell className="text-muted-foreground">{[r.note, idleLabel(r.skipped_passes)].filter(Boolean).join(" · ")}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        )}
      </div>
    </Drawer>
  );
}

const jobLabel = (j: JobRecord) => `${JOB_KIND_LABEL[j.kind] ?? j.kind}${j.subject ? ` · ${j.subject}` : ""}`;

function OneOffJobs() {
  const { jobs } = useJobs();
  const [open, setOpen] = useState<string | null>(null);
  const columns: ListColumn<JobRecord>[] = [
    { id: "job", label: "Job", value: jobLabel, filter: "text", className: "font-medium" },
    { id: "started_by", label: "Started by", value: (j) => j.started_by, filter: "list", className: "text-muted-foreground" },
    { id: "started_at", label: "Started", value: (j) => j.started_at, cell: (j) => (j.started_at ? fmtLocal(j.started_at) : "—"), className: "num" },
    { id: "duration", label: "Duration", value: (j) => (j.started_at ? new Date(j.finished_at ?? Date.now()).getTime() - new Date(j.started_at).getTime() : null), align: "right", cell: (j) => formatDuration(j) || "—" },
    { id: "status", label: "Status", value: (j) => j.status, filter: "list", cell: (j) => <Pill tone={JOB_STATUS_TONE[j.status]}>{j.status}</Pill> },
  ];
  const opened = jobs.find((j) => j.id === open);
  return (
    <>
      <ListView
        id="jobs-oneoff"
        rows={jobs}
        columns={columns}
        rowKey={(j) => j.id}
        noun={{ one: "job", many: "jobs" }}
        search={jobLabel}
        searchPlaceholder="Search jobs…"
        initialSort={{ id: "started_at", dir: "desc" }}
        onRowClick={(j) => setOpen(j.id)}
        selected={(j) => j.id === open}
        empty="No one-off jobs yet."
      />
      {opened && (
        <Drawer open onClose={() => setOpen(null)} title={jobLabel(opened)} className="w-full sm:max-w-md">
          <div className="grid grid-cols-2 gap-3 px-4 pb-4">
            <Fact label="Status"><Pill tone={JOB_STATUS_TONE[opened.status]}>{opened.status}</Pill></Fact>
            <Fact label="Started by">{opened.started_by}</Fact>
            <Fact label="Started">{opened.started_at ? fmtLocal(opened.started_at) : "—"}</Fact>
            <Fact label="Duration">{formatDuration(opened) || "—"}</Fact>
            {summarize(opened) && <div className="col-span-2"><Fact label="Result">{summarize(opened)}</Fact></div>}
          </div>
        </Drawer>
      )}
    </>
  );
}
