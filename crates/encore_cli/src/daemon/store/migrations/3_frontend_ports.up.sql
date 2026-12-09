-- Stable local ports for frontends, so a frontend's dev-server origin
-- (host:port) survives across runs: browsers key cookies/localStorage to it,
-- and OAuth redirect URIs and bookmarks hardcode it.
CREATE TABLE IF NOT EXISTS frontend_port (
    app_id     TEXT    NOT NULL,
    namespace  TEXT    NOT NULL,
    frontend   TEXT    NOT NULL,
    port       INTEGER NOT NULL,
    updated_at TEXT    NOT NULL,
    PRIMARY KEY (app_id, namespace, frontend)
);
