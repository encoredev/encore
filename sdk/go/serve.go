package encore

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/tracing"
)

// Run runs the service until Encore shuts it down, and returns once the
// shutdown is complete: nil if it completed in time, else why not.
//
//	func main() {
//		mux := http.NewServeMux()
//		mux.HandleFunc("GET /orders/{id}", getOrder)
//		if err := encore.Run(mux); err != nil {
//			log.Fatal(err)
//		}
//	}
//
// With a handler, it serves h where Encore assigns the service,
// ENCORE_LISTEN_ADDR (outside Encore on the port PORT names, or 8080), over
// HTTP/1.1 and unencrypted HTTP/2 (h2c). Each request has its trace and
// Request Context in its context, and a server span named after the route
// it matched, as [tracing.Middleware] records it. With nil, it runs the rest
// without a server, as in a worker: a process declared under "workers" in
// encore.service.json. A service's main process must serve, since encore run
// waits for it to accept connections. A service that only handles Pub/Sub
// messages sets "api": false and consumes them in a worker.
//
// It listens, starts the runtime and the service's subscriptions as [Start]
// does, and serves. On SIGTERM or SIGINT, or [shutdown.Begin], the server
// takes no new requests, and Encore closes the infrastructure only once the
// requests in flight are answered and the app's other drains have returned
// (see [sdk.encore.dev/v2/shutdown]), or the time to drain is over. A
// second signal stops waiting for them. Run then returns
// [shutdown.ErrTimeout] or [shutdown.ErrFailed] if the shutdown did not
// complete in time or its cleanup failed.
//
// It returns at once if it cannot listen, as when the address is taken. If
// serving fails later, it shuts down as on a signal and returns the
// failure.
//
// Outside Encore, as under a plain go run, it records no spans, and handles
// SIGTERM and SIGINT itself: the server answers the requests in flight, and
// the drains registered with [shutdown.OnShutdown] run.
func Run(h http.Handler, opts ...Option) error {
	cfg := applyOptions(opts)
	if h == nil {
		return runWithoutServer(cfg)
	}
	if prep, ok := h.(interface{ EncorePrepare() }); ok {
		prep.EncorePrepare()
	}

	ln, err := net.Listen("tcp", ListenAddr())
	if err != nil {
		return fmt.Errorf("encore: Run: %w", err)
	}
	// Outside Encore there is no runtime to record spans into.
	if cfg.tracing && appconf.UnderEncore() {
		h = tracing.Middleware(h)
	}
	srv := &http.Server{
		// A client sending its headers slowly holds a connection: bound it.
		ReadHeaderTimeout: 10 * time.Second,
		Protocols:         new(http.Protocols),
	}
	srv.Protocols.SetHTTP1(true)
	srv.Protocols.SetUnencryptedHTTP2(true)
	for _, fn := range cfg.server {
		fn(srv)
	}
	srv.Addr, srv.Handler = ln.Addr().String(), h

	if appconf.UnderEncore() {
		// Before anything can begin the shutdown: Run returns once it is
		// complete, and Encore must not exit the process first.
		sdkcore.LeaveExitToApp()
		if !cfg.signals {
			shutdown.IgnoreSignals()
		}
	} else if cfg.signals {
		stop := onStopSignal(func() { _ = srv.Shutdown(context.Background()) })
		defer stop()
	}
	shutdown.OnShutdown(srv.Shutdown)
	startWithConfig(cfg)

	err = srv.Serve(ln)
	if errors.Is(err, http.ErrServerClosed) {
		// The shutdown began: wait for the requests in flight and the
		// cleanup.
		return shutdown.Finish().Err()
	}
	err = fmt.Errorf("encore: Run: serving failed: %w", err)
	shutdown.Begin(err)
	if serr := shutdown.Finish().Err(); serr != nil {
		return errors.Join(err, serr)
	}
	return err
}

// runWithoutServer runs a service that serves no HTTP until the shutdown
// is complete.
func runWithoutServer(cfg runConfig) error {
	if !appconf.UnderEncore() {
		startWithConfig(cfg)
		if !cfg.signals {
			return shutdown.Finish().Err()
		}
		done := make(chan struct{})
		stop := onStopSignal(func() { close(done) })
		<-done
		stop()
		return shutdown.Finish().Err()
	}
	sdkcore.LeaveExitToApp()
	if !cfg.signals {
		shutdown.IgnoreSignals()
	}
	startWithConfig(cfg)
	return shutdown.Wait().Err()
}

// onStopSignal calls fn on the first SIGTERM or SIGINT, outside Encore,
// which handles them otherwise. A second one has its default effect, ending
// the process. stop stops waiting for the signal.
func onStopSignal(fn func()) (stop func()) {
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	stopped := make(chan struct{})
	go func() {
		select {
		case <-ctx.Done():
			cancel()
			fn()
		case <-stopped:
		}
	}()
	return func() {
		cancel()
		select {
		case <-stopped:
		default:
			close(stopped)
		}
	}
}

// ListenAddr returns the TCP address the service should listen on:
// ENCORE_LISTEN_ADDR when set by Encore, otherwise ":" + PORT, or ":8080".
func ListenAddr() string {
	if addr := os.Getenv("ENCORE_LISTEN_ADDR"); addr != "" {
		return addr
	}
	if port := os.Getenv("PORT"); port != "" {
		return ":" + port
	}
	return ":8080"
}

// Option configures [Run] and [Start].
type Option func(*runConfig)

type runConfig struct {
	logging       bool
	tracing       bool
	signals       bool
	subscriptions bool
	server        []func(*http.Server)
}

func applyOptions(opts []Option) runConfig {
	cfg := runConfig{
		logging:       true,
		tracing:       true,
		signals:       true,
		subscriptions: true,
	}
	for _, opt := range opts {
		if opt != nil {
			opt(&cfg)
		}
	}
	return cfg
}

// WithoutLogging leaves slog's default logger unchanged instead of installing
// Encore's structured log handler.
func WithoutLogging() Option {
	return func(c *runConfig) { c.logging = false }
}

// WithoutTracing leaves OpenTelemetry's global tracer provider and
// propagator as they are, where [Run] and [Start] otherwise register
// Encore's, and has [Run] serve the handler without a server span for its
// requests: for an app that traces them itself, as with otelhttp. Requests
// then have no trace or Request Context in their context unless the handler
// extracts them, as otelhttp does with [tracing.Propagator].
func WithoutTracing() Option {
	return func(c *runConfig) { c.tracing = false }
}

// WithoutSignals stops [Run] from installing SIGTERM and SIGINT handlers,
// leaving signal handling to the application. Trigger graceful shutdown
// manually with [shutdown.Begin].
func WithoutSignals() Option {
	return func(c *runConfig) { c.signals = false }
}

// WithoutSubscriptions initializes the runtime without starting Pub/Sub
// subscriptions. Call [Start] again later once the service is ready to consume
// messages.
func WithoutSubscriptions() Option {
	return func(c *runConfig) { c.subscriptions = false }
}

// WithServer has fn configure the http.Server Run serves, before it
// serves: its timeouts, ErrorLog or ConnContext, say. Its Addr and Handler
// are Run's, and are set after fn.
func WithServer(fn func(*http.Server)) Option {
	return func(c *runConfig) { c.server = append(c.server, fn) }
}
