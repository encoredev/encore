# Go greeting service

This service runs as part of the [multi-service example](../README.md). It
serves `GET /` from its `go_db` database and `GET /whoami` without accessing
infrastructure. Run `encore check < check.txt` from the app root to exercise
it through the TypeScript service's `/greetings` endpoint.

`tracing.Middleware` continues the incoming trace and names server spans
after the matched route. `tracing.Start` wraps the query in a `load greeting`
span, and `env.NewLogHandler` correlates the `loading greeting` log with it.
The SDK records `go.greetings` by `seeded`, the shared `greetings.served`
counter by `source`, and greeting sizes in the `greeting.size` histogram
(bytes), without installing OpenTelemetry globals.

Build the native Go runtime with `cargo xtask build-go-runtime` from the
repository root before running the app.
