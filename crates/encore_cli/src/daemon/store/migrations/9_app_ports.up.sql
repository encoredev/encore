-- The app port each workspace's last session had, which its next session
-- takes again if it is free (workspace ADR 0010): the origin a browser holds
-- for every component of the app, and the one its cookies are kept against.
CREATE TABLE IF NOT EXISTS app_port (
    app_id     TEXT    NOT NULL,
    workspace  TEXT    NOT NULL,
    port       INTEGER NOT NULL,
    updated_at TEXT    NOT NULL,
    PRIMARY KEY (app_id, workspace)
);
