-- Tracks the git worktrees / jujutsu workspaces seen for each app, so a specific
-- one can be addressed by the `<app-id>#<worktree-name>` reference syntax.
-- Each worktree is a distinct directory (its own app root); the infra namespace
-- is derived from that root, not stored here. Idempotent for coexistence with a
-- Go-created database.

CREATE TABLE IF NOT EXISTS worktree (
    app_id TEXT NOT NULL,        -- platform_id or local_id (matches namespace.app_id)
    name TEXT NOT NULL,          -- git worktree / jj workspace name; "default" for the main/default/no-VCS checkout
    root TEXT NOT NULL,          -- the worktree's app root (filesystem path)
    vcs TEXT NOT NULL,           -- 'git' | 'jj' | 'none'
    created_at TIMESTAMP NOT NULL,
    last_seen_at TIMESTAMP NOT NULL,
    PRIMARY KEY (app_id, name)
);
