# Rust service

Run `encore run` from the [app root](../README.md). This Axum service
serves a SQL-backed greeting at `GET /` and identifies itself at `GET /whoami`.

Axum middleware uses `encore::telemetry::http::start_span` to continue the
trace from TypeScript's `/greetings` fan-out. The SQL query runs inside a
child `load greeting` span from `encore::telemetry::tracer`; the `greeting
loaded` log uses Encore's logger and belongs to the request span.
`GET /` counts greetings with `encore::metrics`: `rust.greetings` by
`seeded` and the shared `greetings.served` by `source`.
