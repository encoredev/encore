CREATE TABLE IF NOT EXISTS worktree (
    app_id TEXT NOT NULL,
    name TEXT NOT NULL,
    root TEXT NOT NULL,
    vcs TEXT NOT NULL,
    created_at TIMESTAMP NOT NULL,
    last_seen_at TIMESTAMP NOT NULL,
    PRIMARY KEY (app_id, name)
);

INSERT OR IGNORE INTO worktree (app_id, name, root, vcs, created_at, last_seen_at)
SELECT app_key, name, root, vcs, created_at, last_seen_at FROM workspace;

DROP INDEX IF EXISTS workspace_repo;
DROP TABLE IF EXISTS workspace;
DROP TABLE IF EXISTS app_registry;
