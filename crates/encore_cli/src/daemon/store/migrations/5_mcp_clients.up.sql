-- The MCP clients that have used each checkout, as each names itself. A
-- record of who has been here, not a list of who may: the endpoints take no
-- credential. See `daemon/mcp/clients.rs`. Times are Unix milliseconds.
CREATE TABLE IF NOT EXISTS mcp_client (
    name       TEXT    NOT NULL,  -- what it calls itself (MCP's clientInfo.name)
    app_key    TEXT    NOT NULL,
    workspace  TEXT    NOT NULL,
    version    TEXT    NOT NULL,  -- its version, as last seen
    first_seen INTEGER NOT NULL,
    last_seen  INTEGER NOT NULL,
    PRIMARY KEY (name, app_key, workspace)
);
