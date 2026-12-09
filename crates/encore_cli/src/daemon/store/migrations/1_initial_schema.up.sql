-- Tracks the local apps the daemon has seen and their infra namespaces.
-- Mirrors the legacy Go CLI's schema (cli/cmd/encore/daemon/migrations) so the
-- two daemons can share `~/.config/encore/encore.db`. Idempotent (IF NOT EXISTS)
-- because the Go daemon may have created these tables already.

CREATE TABLE IF NOT EXISTS app (
    root TEXT PRIMARY KEY,
    local_id TEXT NOT NULL,
    platform_id TEXT NULL, -- NULL if not linked to Encore Cloud
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS namespace (
    id TEXT PRIMARY KEY, -- uuid
    app_id TEXT NOT NULL, -- platform_id or local_id
    name TEXT NOT NULL,
    active BOOL NOT NULL DEFAULT FALSE,
    created_at TIMESTAMP NOT NULL,
    last_active_at TIMESTAMP NULL,
    UNIQUE (app_id, name)
);

-- Ensure there's a single active namespace per app.
CREATE UNIQUE INDEX IF NOT EXISTS active_namespace ON namespace (app_id) WHERE active = true;
