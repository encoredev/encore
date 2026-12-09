# Run TUI architecture: chronological entry feed, status bar, and inspector views

On a TTY, `encore run` boots into a full-screen terminal UI (alt-screen) as the
primary local terminal interface, with structured plain/NDJSON streaming as the
non-TTY / `--ui=plain` / `--json` fallback.

## Layout and interaction model

- **Full-width chronological feed.** The feed opens with where to reach the run
  (dev dashboard, app port, gateways, frontends) and scrolls it away with the
  rest. There are no tiled panes, no sidebar rail, no pane focus, and no
  embedded resource explorers.
- **Entry as the feed unit.** Each top-level row is an **entry** — a request
  (updated in place as it runs, with its correlated log lines, downstream calls,
  and cold starts nested underneath as a tree), a service or database startup,
  or a reload. Requests are named by method and path with the service at the
  end, never by endpoint name, because the Infra SDK does not require an API
  framework. Startup output is folded by default except for warnings and errors.
- **One-line status bar.** A single line above the key bar lists only the
  running services and frontends (not cold units or infrastructure), plus
  failed-request and open-problem counts.
- **Secondary views behind keys.**
  - **Errors view (`e`)** holds open problems (build errors, parse errors, crash
    evidence) until the daemon reports them resolved.
  - **Policies view (`p`)** shows policy findings from the latest parse.
  - **Trace inspector (`⏎`)** expands a selected request into a span waterfall
    and attribute detail, fetching the full OTLP trace on demand from the
    daemon.
- **Standalone data explorers.** Database and object-storage browsing live in
  their own commands (`encore db ui`, `encore object ui`) rather than embedded
  sub-views. Both explorer crates (`encore_db_explorer`,
  `encore_objects_explorer`) keep a host-drivable component contract (state +
  `update(event) -> effects` + `render(frame, area)` with no terminal ownership)
  so any host can drive them cleanly.

## Considered alternatives

- **Tiled multi-pane dashboard (requests, logs, infra, problems)**: rejected.
  Splitting the run across four boxes spent most pixels on chrome and separated
  a request from the log lines it produced.
- **Flat line-by-line log feed**: rejected. With concurrent requests in flight,
  interleaved log lines cannot answer "why did that request fail?", and cold
  starts or failed reloads are hard to read off flat lines.
- **Sidebar rail for units/activity**: built and later removed. Startups and
  open problems are already entries in the feed and Errors view, while the
  one-line status bar answers what is running without taking horizontal width.
- **Embedded resource explorers as sub-views**: built and later removed.
  Browsing a database or bucket is a deliberate detour better served by
  standalone commands hosting the same explorer components.

## Consequences

- Attribution and correlation live in a shared `encore_run_model` crate used by
  both the TUI and the plain/NDJSON formatters (ADR 0003), keeping the TUI
  crate focused on presentation.
- Quitting the TUI detaches from the daemon-owned session (workspace ADR 0001)
  rather than tearing the app down.
