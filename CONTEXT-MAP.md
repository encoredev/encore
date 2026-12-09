# Context Map

## Contexts

- [App Metadata & Parsing](./crates/encore_parser/CONTEXT.md) — how an application's services, resources, and APIs are declared, parsed, and described in app metadata
- [Go Semantics](./crates/encore_gotypes/CONTEXT.md) — how Go source is understood (packages, names, declared types, constants), Encore-unaware, under the Infra SDK's Go discovery
- [TypeScript Semantics](./crates/encore_tstypes/CONTEXT.md) — how TypeScript source is understood (modules, exports, declared types), Encore-unaware; the TS frontend uses its doc-comment reader
- [Edge](./crates/encore_gateway/CONTEXT.md) — the gateways a container serves the public through, and the Middleware that runs in them
- [Telemetry](./crates/encore_telemetry/src/CONTEXT.md) — traces, logs, and metrics modeled on OpenTelemetry, exported over OTLP; semantic-convention constants, OTLP types, the log format and the console writer in the same crate
- [Durable Workflows](./crates/encore_workflow/CONTEXT.md) — long-running, failure-surviving orchestration: workflows, steps, runs, and the engine that executes them
- [Service Build & Packaging](./crates/encore_cli/src/daemon/build/CONTEXT.md) — how a service is compiled into release artifacts and packaged for delivery (disk folder or Docker image)
- [Process Supervision](./crates/encore_procmgr/CONTEXT.md) — how long-running processes and resources are started, kept up, stopped and replaced in dependency order: units, their definitions, and the instances that run them
- [Local Sessions](./crates/encore_cli/src/daemon/workspace/CONTEXT.md) — how the daemon keeps an app open between commands: which app a checkout is and what its data is kept under, workspaces and their sessions, the clients attached to them, what is running, idle or stale, and the telemetry store its history is read from, the Pub/Sub broker that keeps its messages, and the one API every client — the CLI, the dev dashboard — reaches all of it through

## Relationships

- **Go Semantics → App Metadata**: the Infra SDK's Go discovery in `encore_parser` resolves names, types, and cross-resource references through the Go semantic layer, and so does the Go API Framework's analysis (`encore_goapi`), which reads its endpoints' directives, signatures and payload types from declarations
- **App Metadata → Telemetry**: telemetry identifies services, endpoints, and resources by their declared names; Encore's backends enrich spans with endpoint identity at read time from app metadata
- **App Metadata → Service Build & Packaging**: a service's build (its language's, or a `cmd` of its own), the command its release starts with and its image's base are declared in its `encore.service.json` and read from the parser's native metadata; image groups (in `encore.build.toml`) combine services into images
- **App Metadata → Durable Workflows**: Workflows and Steps are resources declared by a Service; the declaring Service hosts all of a Workflow's Runs
- **Durable Workflows → Telemetry**: Runs and Steps emit spans, linked across resume boundaries
- **Telemetry → Local Sessions**: a workspace's telemetry store keeps the app's spans and log records in the OTLP data model; the daemon's own observations are log records with an event name
- **App Metadata → Local Sessions**: a change is re-parsed incrementally, and per-service build fingerprints from the parse decide which running services are stale
- **App Metadata → Local Sessions (clients)**: the parse says what each service, frontend and suite has clients of — the surfaces of the services it calls — and the daemon generates the clients from them into its `encore_gen`, running the protoc plugins it installs as components for gRPC messages (parser ADR 0019)
- **App Metadata → Edge**: a Gateway's host, routes and CORS policy are declared in app metadata; a service-hosted Gateway's program is a Service, built and run as one
- **Edge → Service Build & Packaging**: the Supervisor is the container's edge, and each Gateway Program is a process of the image
- **App Metadata → Local Sessions (system tests)**: a Suite's tests run against its workspace's test session, which the daemon opens for the first test process started in the Suite's directory
- **Local Sessions → Telemetry (a test's browser)**: a test session runs the browser a system test drives, and stands between it and the test's tool and between it and the app: each statement, action and request is a span of the test's trace, with what the app did for a request under it, and what the pages showed is kept as a recording when the test fails
- **Process Supervision → Local Sessions**: a session runs each service, frontend and infrastructure resource as a unit; a service's build that runs is an instance of its unit, and a rebuild is a new instance beside the one serving
- **Process Supervision → Edge**: the Supervisor runs a container's processes as units
- **App Metadata → Local Sessions (Pub/Sub)**: a subscription's declared retry policy and message retention decide when the broker makes a message a dead letter and when it expires
