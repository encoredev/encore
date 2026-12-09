# express-hello-world

A minimal Express "Hello, World!" HTTP server used as a test fixture for the
Encore parser and local run orchestrator. It uses [Bun](https://bun.sh) as the
package manager and runtime.

The `encore.service.json` declares the service and how `encore run` starts it
(its `dev` command):

```json
{
  "name": "express-hello-world",
  "lang": "typescript",
  "dev": { "cmd": ["bun", "run", "start"] },
  "api": {
    "specs": [{ "type": "http", "prefix": "/", "name": "express_hello_world" }],
    "expose": [{ "gateway": "api", "path": "/{*rest}" }]
  }
}
```

When started by Encore's local run, the service binds the address passed in the
`ENCORE_LISTEN_ADDR` environment variable; run standalone it falls back to
`PORT` (or `3000`).

## Tracing and logs

`@encore.dev/sdk/tracing/node` wraps the Express listener on Bun's `node:http`
server. It extracts trace and Encore Request Context and keeps the server span
open until the response finishes, including streamed downloads. The `add user`
span from `@encore.dev/sdk/tracing` and the SDK's database spans join the same
trace. Inspect it with `encore trace list` and `encore trace get <id>`.

`@encore.dev/sdk/log` correlates the `users` logger's `adding user` record with
its active trace and span. `console.log` stays on stdout.

## Metrics

`PUT /files/:name` counts uploads by outcome with the Encore metric `uploads`.
Inspect it with `encore metrics list`.

## Develop

```sh
bun install   # install dependencies (writes bun.lock)
bun run start # start the server (http://localhost:3000)
```
