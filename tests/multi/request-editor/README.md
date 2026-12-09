# request-editor fixture

A small app for trying the dev dashboard's request editor against real
services of every API kind. The services are plain Bun servers (no Encore SDK),
so the app starts in seconds.

| Service    | API kind    | What it does                                                        |
| ---------- | ----------- | ------------------------------------------------------------------- |
| `orders`   | OpenAPI     | `GET /orders/{id}`, `POST /orders` (422 without `customerId`)       |
| `catalog`  | GraphQL     | `product(id)` query, `renameProduct` mutation, at `/graphql`        |
| `payments` | gRPC        | `Charge` (unary), `WatchCharges` (server streaming, 5 events 1s apart), `UploadReceipts` (client streaming), `ChargeChat` (bidirectional) |
| `llm`      | passthrough | Everything under `/llm` is echoed back                              |

The services log JSON lines in the SDK's format, so the daemon parses them as
structured logs.

## Running

```sh
bun install
encore run   # the v2 CLI, e.g. target/debug/encore from the repo root
```

Then open the dev dashboard's Requests page, focus the URL bar and pick an
endpoint.
