# OTel globals: SDK entrypoints register tracer provider and propagator, nothing at import

An app adopting Encore may already have its own OpenTelemetry setup, so no SDK
installs any OpenTelemetry global at import time or when the runtime lazily
initializes on first use. Meter and logger providers are never registered
globally; each SDK exposes `tracerProvider` / `meterProvider` accessors for
explicit wiring.

When an app explicitly calls an Encore entrypoint (`start` or `run`) with
tracing enabled (the default), Encore registers its tracer provider and
propagator as the OpenTelemetry globals — preserving the app's own globals
wherever the language's OpenTelemetry API can detect them. Opting out of
tracing (`WithoutTracing()`, `tracing=False`, `without_tracing()`,
`tracing: false`) registers neither.

## Per language

- **Go**: `encore.Start` and `encore.Run` register `tracing.TracerProvider()`
  and `tracing.Propagator()`, each only while the global is still the default
  no-op one from package initialization.
- **Python**: `encore.start()` and `encore.run` register
  `encore.tracing.tracer_provider()` while the global is still OpenTelemetry's
  proxy provider, and compose Request Context extraction onto the global
  propagator (the Python API cannot tell whether the app replaced the default
  propagator).
- **TypeScript**: `start` and `run` register `tracerProvider()`, a propagator
  of W3C Trace Context and Request Context extraction, and Encore's context
  manager, each only when none is registered. The TypeScript API framework
  likewise installs Encore's context manager when absent so active spans track
  requests.
- **Rust**: `encore::start`, `run`, and `run_worker` set
  `encore::telemetry::tracer_provider()` and `encore::telemetry::propagator()`
  once per process. Because the Rust OpenTelemetry API cannot inspect whether a
  global was already registered, these replace prior registrations; anything
  registered afterwards wins.

The global propagator injects W3C Trace Context only. Request Context fields
are extracted from incoming requests and injected exclusively by Encore
`services` clients so they never leak to third-party hosts.

## Considered Options

- **Accessors only (never register globals)**: rejected — every app using
  OpenTelemetry instrumentation had to repeat the same boilerplate, and
  forgetting produced silent no-ops despite calling `start`/`run`.
- **Register globals at import or lazy runtime init**: rejected — the app has
  not opted in yet and cannot disable tracing before globals are mutated.
- **Register a tracer provider without a propagator**: rejected — instrumented
  servers would start new root traces for every request and drop Request
  Context.
- **Register globals in tests**: rejected for Python and TypeScript, whose
  OpenTelemetry APIs allow only one registration per process and would block
  test-supplied providers. (Go's `tracingtest.Install` explicitly opts in.)

## Consequences

- An app that calls neither `start` nor `run` gets no OpenTelemetry globals;
  Encore's own infra spans, gateway spans, payload events, and Encore metrics
  still export regardless.
- Registration order matters per language: Python and TypeScript keep the first
  registration (an app's own must precede `start`/`run`), while Go and Rust
  keep the last (and Go also preserves an earlier registration).
- FastAPI's native telemetry records through the global tracer provider; the
  Python ASGI middleware disables it on requests it already wraps so each
  request gets one server span.
- Metrics remain opt-in for global registration via `meter_provider()`
  ([ADR 0008](0008-metrics-through-the-otel-api.md)).
