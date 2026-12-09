package encore

import (
	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
)

// Start initializes the Encore runtime, installs structured logging, registers
// Encore's OpenTelemetry tracer provider and propagator, and starts the
// service's Pub/Sub subscriptions without owning the HTTP server or OS signal
// handlers. Call it in main once the service is ready to handle messages:
//
//	func main() {
//		encore.Start()
//		// ...serve the application's API...
//	}
//
// Options may opt out of individual subsystems (for example, [WithoutLogging],
// [WithoutTracing] or [WithoutSubscriptions]). Start never installs OS signal
// handlers; wire graceful shutdown through [sdk.encore.dev/v2/shutdown] when
// bringing your own server.
//
// Start makes [tracing.TracerProvider] and [tracing.Propagator]
// OpenTelemetry's global tracer provider and propagator, so instrumentation
// that reads the globals, as otelhttp does, records through Encore. It
// replaces neither where the app has registered its own before the call, and
// [WithoutTracing] leaves both alone.
//
// Other infrastructure resources (such as databases and buckets) initialize
// lazily on first use, so they do not require Start. Pub/Sub subscriptions,
// however, do not receive messages until Start is called, and Encore logs a
// warning if an application with subscriptions never calls it. Shortly after
// Start starts subscriptions, the runtime also warns about any declared
// subscription in this service that has no registered handler (for example, one
// defined in an unimported package).
//
// [Run] calls Start automatically.
//
// Start is idempotent per subsystem: calling Start with [WithoutSubscriptions]
// early and calling Start again later initializes logging/runtime first and
// starts subscriptions on the second call. Outside Encore (such as under plain
// "go run"), runtime and subscription startup do nothing and no OpenTelemetry
// global is registered, while logging setup still applies unless
// [WithoutLogging] is passed.
func Start(opts ...Option) {
	cfg := applyOptions(opts)
	startWithConfig(cfg)
}

func startWithConfig(cfg runConfig) {
	if cfg.logging {
		sdkcore.InitLogging()
	}
	if !appconf.UnderEncore() {
		return
	}
	sdkcore.Get()
	if cfg.tracing {
		installOTelGlobals()
	}
	if cfg.subscriptions {
		sdkcore.Start()
	}
}
