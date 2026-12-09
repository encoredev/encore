# MCP app parts

What every MCP app view of Encore's is built on, whichever server serves it:

- `common.css`: the look of Encore's dashboards (the webapp's colours,
  type and shapes), in the host's light or dark mode.
- `bridge.js`: the view's side of the MCP Apps protocol (`app.start`,
  `app.callTool`, `app.message`, ...).

A view's page has `<!-- encore:shared -->` in its `<head>`, and the server
puts both files in its place before serving the page.

**The CLI** embeds them from here (`crates/encore_cli/src/daemon/mcp/apps.rs`).

**Encore Cloud** keeps a copy of both in the platform repo
(`server/api/tool/mcpapp/shared/`), with the commit it was copied from and
the copies' hashes in `SOURCE`. The platform builds against the legacy
encore tree, which also claims the `encr.dev` module path, so it cannot import
them from here yet. After changing either file here, run the platform's
`server/api/tool/mcpapp/shared/sync.sh` with this repo's checkout; the
platform's tests fail on a copy edited there instead.

The views themselves are not shared: each server's data is its own, so each
server has its own views, written with the same classes and bridge.
