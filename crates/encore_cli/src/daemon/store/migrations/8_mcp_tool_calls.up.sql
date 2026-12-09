-- The tools MCP clients called about each checkout, for the developer to see
-- what their agent did. Only the latest few hundred per checkout are kept. See
-- `daemon/mcp/clients.rs`. Times are Unix milliseconds.
CREATE TABLE IF NOT EXISTS mcp_tool_call (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    app_key     TEXT    NOT NULL,
    workspace   TEXT    NOT NULL,
    client      TEXT    NOT NULL,  -- what the client calls itself; '' when it didn't say
    tool        TEXT    NOT NULL,
    arguments   TEXT    NOT NULL,  -- a JSON object, without `app`, values shortened
    started     INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    failed      INTEGER NOT NULL   -- 1 when the tool answered with an error
);

CREATE INDEX IF NOT EXISTS mcp_tool_call_by_checkout ON mcp_tool_call (app_key, workspace, started);
