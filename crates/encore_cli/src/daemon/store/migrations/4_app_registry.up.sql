-- The daemon's own record of the apps on this machine and the checkouts of
-- each. Written only by this daemon: the `app` table is shared with the legacy
-- Go daemon, which replaces a row by its root with an id of its own, so
-- nothing kept there can be relied on to stay.

-- An app, as this machine knows it.
CREATE TABLE app_registry (
    key TEXT PRIMARY KEY,        -- storage key: set when the app is first seen and never changed;
                                 -- names the container, volume and telemetry path
    cloud_id TEXT UNIQUE,        -- Encore Cloud app id when linked, else NULL
    created_at TIMESTAMP NOT NULL
);

-- A checkout of an app. Replaces `worktree`.
CREATE TABLE workspace (
    root TEXT PRIMARY KEY,       -- canonical app root
    app_key TEXT NOT NULL REFERENCES app_registry (key),
    name TEXT NOT NULL,          -- unique within the app
    vcs TEXT NOT NULL,           -- 'git' | 'jj' | 'none'
    repo TEXT,                   -- the repository every checkout of it shares, and the app's
                                 -- path inside it; '' when not under version control, NULL
                                 -- when not yet looked at
    created_at TIMESTAMP NOT NULL,
    last_seen_at TIMESTAMP NOT NULL,
    UNIQUE (app_key, name)
);
CREATE INDEX workspace_repo ON workspace (repo);

-- Every app `worktree` knew keeps its id as its key, so its container, volume
-- and telemetry stay where they are. Whether it is linked is learned when it
-- is next seen.
INSERT OR IGNORE INTO app_registry (key, cloud_id, created_at)
SELECT app_id, NULL, MIN(created_at) FROM worktree GROUP BY app_id;

-- `worktree` was keyed by (app, name), so two checkouts with the same name
-- took turns at one row, and one root could be left under several names. The
-- most recently seen row for a root is the one that says where it is now.
INSERT OR IGNORE INTO workspace (root, app_key, name, vcs, repo, created_at, last_seen_at)
SELECT root, app_id, name, vcs, NULL, created_at, last_seen_at
FROM worktree ORDER BY last_seen_at DESC;

DROP TABLE worktree;
