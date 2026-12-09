-- Whether a tool call was of an Encore Platform tool, which `encore mcp`
-- called about the checkout's linked app and told the daemon of. See
-- `daemon/mcp/clients.rs`.
ALTER TABLE mcp_tool_call ADD COLUMN platform INTEGER NOT NULL DEFAULT 0;
