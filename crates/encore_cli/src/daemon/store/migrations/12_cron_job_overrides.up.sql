-- Whether a cron job runs on schedule in a workspace's sessions, where the
-- developer (or an agent of theirs) set it otherwise than the job's
-- declaration (`run_in.local`) says. A row is an override; no row, the
-- declaration.
CREATE TABLE IF NOT EXISTS cron_job_override (
    app_id      TEXT    NOT NULL,
    workspace   TEXT    NOT NULL,
    job         TEXT    NOT NULL,
    run_locally INTEGER NOT NULL,
    updated_at  TEXT    NOT NULL,
    PRIMARY KEY (app_id, workspace, job)
);
