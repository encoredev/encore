// Package encore is the entry point for the Encore Cloud SDK for Go
// (`sdk.encore.dev/v2`). Keep your existing net/http handlers and declare
// infrastructure in Go. For example, the [webhook processor] publishes
// events to a Pub/Sub topic and stores them in PostgreSQL.
//
// The Encore CLI runs your service and its infrastructure locally for
// development and testing. The optional Encore Platform can provision
// those resources and deploy your service to your AWS account or Google
// Cloud project.
//
// Call [Run] from main to serve an [http.Handler] until graceful shutdown.
// If you run your own HTTP server, call [Start] to initialize the runtime,
// logging, and Pub/Sub subscriptions.
//
// The rest of the SDK is organized into subpackages:
//
//   - [sdk.encore.dev/v2/env]: application, environment, and deployment metadata
//     and the URLs of services, gateways, and frontends.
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
//   - [sdk.encore.dev/v2/reqctx]: Request Context values propagated across
//     service calls (such as authenticated user data).
//   - [sdk.encore.dev/v2/shutdown]: graceful shutdown hooks.
//   - [sdk.encore.dev/v2/gateway]: middleware for service-hosted gateways
//     (authentication, rate limiting, and metering for public requests).
//
// To define typed endpoints, use api.Service[S] or api.Stateless from
// [framework.encore.dev/v2/api]. This optional framework builds on the SDK.
//
// For more information, visit https://encore.dev/docs/go.
//
// [webhook processor]: https://github.com/encoredev/examples/tree/cloud-sdk/services/go-webhook-processor
package encore
