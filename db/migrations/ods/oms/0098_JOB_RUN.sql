-- One row per recorded pass of a recurring background loop: a pass that did
-- something, a failed pass, or an idle pass of a slow job. The writer task
-- inserts rows and a daily prune keeps the newest 200 rows of each job.
-- Runtime-role grants come from db/access/ods.sql (GRANT ON ALL TABLES).

CREATE TABLE job_run (
    id             BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    job            TEXT NOT NULL,
    started_at     TIMESTAMPTZ NOT NULL,
    finished_at    TIMESTAMPTZ NOT NULL,
    status         TEXT NOT NULL CHECK (status IN ('ok', 'failed')),
    note           TEXT NOT NULL DEFAULT '' CHECK (char_length(note) <= 200),
    skipped_passes INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX job_run_job_started ON job_run (job, started_at DESC, id DESC);
