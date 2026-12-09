-- What `encore migrate` keeps on this machine only. The migration's record
-- itself is in the checkout (`.encore/migration/`); see
-- `daemon/migrate/store.rs`. Times are Unix milliseconds.

-- Each agent session of a migration: the ACP session to resume, and the
-- token its MCP server is reached with.
CREATE TABLE IF NOT EXISTS migration_agent_session (
    app_key     TEXT    NOT NULL,
    workspace   TEXT    NOT NULL,
    session     TEXT    NOT NULL,  -- "lead", or a service's name
    agent       TEXT    NOT NULL,  -- the ACP registry id it runs
    acp_session TEXT    NOT NULL,  -- the agent's own session id, or ''
    token       TEXT    NOT NULL UNIQUE,
    updated     INTEGER NOT NULL,
    PRIMARY KEY (app_key, workspace, session)
);

-- Snapshots of the working tree, as git trees: before and after each change
-- ("change:<id>:before", ":after"), and the last one each service was seen
-- at ("service:<name>"), which drift is found against.
CREATE TABLE IF NOT EXISTS migration_tree (
    app_key   TEXT    NOT NULL,
    workspace TEXT    NOT NULL,
    name      TEXT    NOT NULL,
    tree      TEXT    NOT NULL,
    updated   INTEGER NOT NULL,
    PRIMARY KEY (app_key, workspace, name)
);

-- The environment a migration's agents are started in: the one the last
-- client that brought one gave, as KEY=VALUE lines in JSON.
CREATE TABLE IF NOT EXISTS migration_environment (
    app_key   TEXT    NOT NULL,
    workspace TEXT    NOT NULL,
    environ   TEXT    NOT NULL,
    updated   INTEGER NOT NULL,
    PRIMARY KEY (app_key, workspace)
);
