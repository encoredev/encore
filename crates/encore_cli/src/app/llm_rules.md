# Encore Cloud SDK (v2)

Start at `encore.app.json`. Keep the app's framework. For a new service:
`encore service templates --lang <language> --category framework`, then
`encore service new <name> --template <id>`. Read the source and manifest it
lists. Skip dependency trees (`.venv`, `node_modules`) when exploring files.
Bind to `ENCORE_LISTEN_ADDR`. Declare resources in code with literal names.

In `encore.service.json`, `api.specs` describes what the service serves.
There is no default gateway. Declare one in a sibling directory's
`encore.gateway.json` (e.g. `{"name":"api"}`). Use `api.expose` for public routes:

```json
{"api": {
  "specs": [{"type":"http","prefix":"/items"}],
  "expose": [{"gateway":"api","path":"/items"},{"gateway":"api","path":"/items/{id}"}]
}}
```

Omit private routes from `expose`. Use `src` and `dst` for rewrites.
Exposure does not authenticate callers.

For missing details use `encore docs search "topic" --lang <language>`
then `encore docs get <section> [section...]`, or MCP `docs_search` and
`docs_get` (`sections` for several). Use `--examples` for code only.
Use `encore explain <code>` for diagnostics.

Verify status and body with MCP `call` (absolute app path) or a single spec:
`encore check 'curl gateway://api/items -i; curl service://orders/items -i'`.
Put curl flags after the URL. Add `--no-fail -i` for expected errors.
Both tools start the app automatically. Use `encore run` for interactive work.
