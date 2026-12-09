# Logs are collected from process output, not the OTel logs API

Every app log leaves its process as printed output. The process manager writes each child's stdout and stderr to a process log file in CRI log format, and a log collector, one task per supervisor, reads the files, re-emits each record labeled with its process on the stream it was read from, and exports it over OTLP when a telemetry destination is configured. Process output is the only source that covers every app, logging library, and crash (panics, tracebacks, segfaults), and one path means no duplicates. The SDK has no OTel `LoggerProvider`; logging integrations (`slog.Handler`, a `tracing` layer, a `logging.Handler`, an Encore logger in TypeScript) print the Encore log format natively in their language, which the log collector parses for severity, attributes, and trace correlation. The SDK core never prints: the runtime's own lines reach the host's logging facade through the host bridge. Payload events stay in the telemetry pipeline, following their trace's sampling decision, and are never printed.

## Considered Options

- **Two backends, OTel log records and a console writer**: rejected — an app using both ships every log twice, and crash output reaches neither.
- **An OTel `LoggerProvider` printing through the console writer**: rejected — one way to get Encore's format, through each language's logging facade.
- **Heuristic parsing of third-party formats**: rejected — an open-ended list of key names, and wrong guesses corrupt severity and correlation. Other JSON keeps its fields as attributes; anything else is a raw record.
- **Children inherit the container's stdout; the collector tees from pipes**: rejected — files decouple a slow collector or destination from the child's writes, and CRI framing keeps read time, stream, and partial lines.

## Consequences

- One line, one record: multi-line crash output arrives as consecutive raw records.
- Log records are never sampled; correlation to a dropped trace is best-effort.
- Only the supervisor's own records reach the log collector in-process, without a file.
- Locally the console encoder is `json`; the daemon's log collector stores records with traces and the run TUI renders them.
- The log collector has its own destinations, apart from the tail samplers'.
