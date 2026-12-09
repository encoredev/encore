-- The bug reports filed from this machine with the MCP server's `bug_report`
-- tool, and where each stands as the platform last said. See
-- `daemon/bug_reports.rs`. Times are Unix milliseconds.
CREATE TABLE IF NOT EXISTS bug_report (
    id                TEXT    PRIMARY KEY,  -- the platform's: bug_…
    kind              TEXT    NOT NULL,     -- bug | friction
    title             TEXT    NOT NULL,
    -- What was sent, for the developer to see.
    description       TEXT    NOT NULL,
    reproducer        TEXT    NOT NULL,
    app_root          TEXT    NOT NULL,     -- the app it was filed about; '' for none
    app_id            TEXT    NOT NULL,     -- its id when linked to Encore Cloud; '' when not
    client            TEXT    NOT NULL,     -- the MCP client that filed it
    encore_version    TEXT    NOT NULL,     -- the CLI that filed it
    filed_at          INTEGER NOT NULL,
    status            TEXT    NOT NULL,     -- open | in_progress | fixed | released | closed
    status_detail     TEXT    NOT NULL DEFAULT '',
    fixed_in_version  TEXT    NOT NULL DEFAULT '',
    pull_requests     TEXT    NOT NULL DEFAULT '[]',  -- JSON, the public ones
    status_changed_at INTEGER NOT NULL,     -- when this daemon saw it change
    checked_at        INTEGER,              -- when the platform was last asked
    seen_at           INTEGER,              -- when the developer last saw it in the dashboard
    told_at           INTEGER               -- when an agent was last told of it
);

CREATE INDEX IF NOT EXISTS bug_report_by_filed ON bug_report (filed_at);
