// Package encore is the root of the Encore Cloud SDK for Go (`sdk.encore.dev/v2`).
// It provides [Run] to run a service's net/http handler from main until
// graceful shutdown, and [Start] to initialize the runtime, logging, and
// Pub/Sub subscriptions when serving another way. The rest of the SDK is organized
// into subpackages:
//
//   - [sdk.encore.dev/v2/env]: application, environment, and deployment metadata.
//   - [sdk.encore.dev/v2/storage/postgres], [sdk.encore.dev/v2/storage/redis],
//     [sdk.encore.dev/v2/storage/clickhouse], and [sdk.encore.dev/v2/storage/objects]:
//     SQL databases, Redis, ClickHouse, and object storage buckets.
//   - [sdk.encore.dev/v2/pubsub]: Pub/Sub topics and subscriptions.
//   - [sdk.encore.dev/v2/cron]: cron jobs.
//   - [sdk.encore.dev/v2/config]: runtime configuration values.
//   - [sdk.encore.dev/v2/secrets]: application secrets.
//   - [sdk.encore.dev/v2/metrics]: counters, gauges, and histograms.
//   - [sdk.encore.dev/v2/tracing] and [sdk.encore.dev/v2/redaction]: distributed
//     tracing and telemetry redaction.
//   - [sdk.encore.dev/v2/clients]: calling other services in the application.
//   - [sdk.encore.dev/v2/env]: application metadata and the URLs of services,
//     gateways, and frontends.
//   - [sdk.encore.dev/v2/reqctx]: Request Context values propagated across
//     service calls (such as authenticated user data).
//   - [sdk.encore.dev/v2/shutdown]: graceful shutdown hooks.
//   - [sdk.encore.dev/v2/gateway]: middleware for service-hosted gateways
//     (authentication, rate limiting, and metering for public requests).
//
// Encore's API framework for typed //encore:api endpoints lives in a separate
// module built on this SDK: framework.encore.dev/v2.
//
// For more information, visit https://encore.dev/docs/go.
package encore
