# TypeScript service

Express runs on Bun's `node:http` server, with the listener wrapped by
`@encore.dev/sdk/tracing/node`. Incoming trace and Encore Request Context are
active in route handlers. `GET /greetings` uses `service` from
`@encore.dev/sdk/env` and `fetch` from `@encore.dev/sdk/clients` to call Go,
Python, and Rust. The SDK creates client
spans for sampled calls and forwards both contexts to those services.

The `load greeting` span wraps the database lookup. The `greetings` logger
correlates `collecting greetings` with the active trace, and the `greetings`
and shared `greetings.served` counters record where greetings came from.
