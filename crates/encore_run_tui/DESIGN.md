# Run TUI — Design

The full-screen terminal UI that `encore run` boots into: a **feed** carrying
what the run is doing, opening with where to reach it, over a one-line
**status bar** of what is running. This document
consolidates the design; the durable decisions live in
[`docs/adr/`](./docs/adr/) and the vocabulary in [`CONTEXT.md`](./CONTEXT.md).

## Resolved decisions

| # | Decision | Choice | ADR |
|---|----------|--------|-----|
| 1 | TUI role & layout | Default TTY UI: full-width chronological entry feed opening with addresses over a one-line status bar, with Errors, Policies, and trace inspector views behind keys; no rail, tiled panes, or embedded explorers | [0001](./docs/adr/0001-tui-is-default-primary-run-ui.md) |
| 2 | Spine & wire protocol | Proxy is the spine (every request → a row, traces optional) over a structured `RunMessage` event stream from the daemon | [0002](./docs/adr/0002-proxy-spined-request-feed-with-trace-enrichment.md) |
| 3 | Plain & JSON output | NDJSON records ordered by entry; `--ui=plain` / non-TTY text is a formatter over them | [0003](./docs/adr/0003-entries-ordered-like-a-build-log.md) |
| 4 | Attach model | Ctrl+C stops a foreground app when safe. `q` backgrounds it. Both leave an existing run alone. | [workspace 0001](../encore_cli/src/daemon/workspace/docs/adr/0001-the-daemon-owns-the-run.md) |

## The pipeline

Everything that presents a run goes through `encore_run_model`:

```
daemon ──RunMessage──▶ RunEvent ──▶ Correlator ──▶ Record ─┬─▶ Feed ───────▶ TUI (this crate)
        (run_ui.rs)                 (attribution)          │   (entries, redrawn in place)
                                                           └─▶ Serializer ─▶ NDJSON ─┬─▶ --json
                                                               (ordered by entry)    └─▶ Pretty ─▶ --ui=plain
```

The daemon stores every `RunMessage` in the app's telemetry store as it is
reported. `encore logs` reads a run's messages back and puts them through this
same pipeline, so a run that is over reads like one that is live.

- **Correlator** attributes each event to an entry and a depth. A log line goes
  under the request or call whose span it names. A span it hasn't seen is the
  service's own, inside a hop the proxy made: the line goes under the request
  of its trace to its service that was in flight when it was logged (the latest
  to begin, then to end, if several were; the nearest in time, if none was),
  else under the trace's request. A line with no trace goes under a request
  (marked `inferred`) only if that request was the one of its service running
  when the line was written: begun by then, not yet ended, and no other of its
  service running too. Failing that, it is a line of its own. Output a process
  buffers is stamped when it is flushed, so a line printed at startup can
  still be put under a request it predates. A request that arrives with a
  `traceparent` naming a span of another request is a **call** under it. A
  start made for a held request is a `START` row under that request.
- **Feed** keeps entries in the order they began and updates them as records
  arrive, which is what lets a row gain its status in place. A record names
  the row it sits under (a call's span, a nested startup); the feed puts it
  among what that row already has, in the order things happened, so rows stay
  in tree order whatever arrived in between.
- **Serializer** delays records until they can be written without interleaving
  (ADR 0003). The TUI doesn't use it: a screen can go back and redraw.

## Where the data comes from

```
client ─HTTP─▶ gateway ─▶ reverse proxy (pingora)
                            • continues an incoming traceparent, else starts a trace
                            • RequestStarted{id, trace, span, parent span}   ── the SPINE
                            • resolves the service (starting it if cold) → held_ms
                            • RequestEnded{status, duration, held}
                                   │
                                   ▼
                          service process (procmgr unit)
                            • build step → Building;  spawned → Starting;  accepting → Active
                            • stdout/stderr → process log file → log collector
                              → Output / Log{trace_id, span_id when it has a request}
                            • spans → local telemetry receiver → trace store
```

- **Unit state** comes from procmgr. A unit with a build step reports
  `Building`; a service is `Active` only once it accepts connections. Each start
  carries its **cause**.
- **Cold units** are announced after the parse: every declared service and
  database that hasn't been started shows as cold.
- **Reloads** are bracketed by a pair of `RunReload` messages. A changed service
  is rebuilt and started *beside* the running one and takes over when ready
  (`Run::restart_service`); if it fails, the previous build keeps serving.
- **Problems** are derived in `forward_events` from procmgr's failure reports
  (with the unit's recent output as evidence) and from parse errors.
- **Usage** is sampled every 2s over each unit's process tree (`run/stats.rs`).
- **Traces** are fetched on demand (`fetch_trace` → `RunTrace`), flattened in the
  daemon (`run/traceview.rs`) so the client needs no trace decoding. Services
  send spans in batches, so a trace read just after its request may lack some:
  `RunTrace.complete` says every span has ended and every parent is present.
- **Pubsub wake**: the NSQ emulator reports each publish; a cold subscriber of
  the topic is started with the cause `delivery on <topic>`.

## The screen

```
  ● myapp is running  ·  watching for changes

  Dev Dashboard:  http://127.0.0.1:9400/myapp
  App:            http://127.0.0.1:4000/
  Gateway api:    http://api.localhost:4000
  Frontend web:   http://web.localhost:4000

  12:04:28.911 GET    /users/me                   200    12ms  ▋           users
▾ 12:04:31.204 POST   /orders                   ✗ 500    88ms  ████▍       orders
    ├ INFO  creating order user=55 items=3
    ├ CALL  billing  POST /charge  ✗ 402 71ms
    │ └ ERROR billing  insufficient funds user=55
    └ ERROR charge failed
  12:04:31.290 PUBSUB order-created               ack    18ms  ▉           email
  ───────────── 3m 30s quiet ─────────────────────────────────────────────
▾ 12:08:01.118 POST   /invoices                   201   1.93s  ▒▒▒▒▒▒▒▒▒█  billing   cold start 1.80s
    ├ START svc billing  build 1.21s · listening :4103  1.62s   ⋯ 4 startup lines z
    └ INFO  invoice created id=881
  12:08:10.114 ✗ changed email/subscriptions.py · 1 error — keeping the previous build running  e errors
  12:08:14.301 GET    /orders/export.csv          ◍     800ms  ██████████  orders    in flight
 ◍ billing  ● orders  ● users  ● web                                                            ✗ 1 failed request · ▲ 1 error e
 ↑↓ select  e errors  f filter · all  ? help  q background  ^C stop
```

There is no fixed header: the addresses open the feed and the counts are in
the status bar.

**Status bar.** One line above the key bar. On the right, how many requests
have failed and how many problems are open (`e`). On the left, services, then frontends, each as
`<glyph> <name>` — `◍` on its way up, `●` up, `✗` failed. Cold services and
infrastructure aren't listed. What doesn't fit is counted (`+3`).

**Startup summary.** The feed opens with where to reach the run: the dev
dashboard, the service proxy, each gateway, and each frontend (added once the
app is parsed). It scrolls away with the rest, whatever the screen's width.

A line too long for the screen wraps, its rows lined up under where its text
began; nothing in the feed is cut off.

**Feed rows.**

- **Request** — time, method (or `PUBSUB` / `CRON`), path, status, latency, a
  latency bar (linear, full at 200ms; the `▒` part is time held for a cold
  start), service. In flight it shows `◍` and its elapsed time.
- **Children** — log lines, raw output, `CALL`s (completed in place), `START`
  rows for a service or database that started for this request. Indented a
  little, drawn as a tree. Shown by default; `tab` hides them for the selected request.
  A request with children leads with `▾` when they are shown and `▸` when
  they are hidden.
- **Startup** — `▸ 12:04:31.000 START svc users  900ms · build 400ms`, drawn like
  the `START` row under a request. What the service wrote while coming up is
  inside it: folded by default, unless it has a warning or an error to show.
  Selected and folded like a request.
- **Reload** — `• changed <files> · restarting <services>`, or `✗ … · 1 error —
  keeping the previous build running`.
- **Database start** — `START postgres db orders  created · 3 migrations applied
  190ms`: a line of its own, completed in place with how it turned out, and
  kept. The rest of the infrastructure starts with the run and has no line.
- **Quiet divider** — between entries more than 30s apart.
- **Narration** — `•` lines: notices, the run stopping. Not `▸`, which marks
  something folded that can be unfolded.

**Errors view** (`e`). The open problems, newest first; the selected one with its
command, exit code, attempts, and the tail of its output (or, for a parse error,
its diagnostics from the top). `r` retries, `⏎` opens the file the error names,
`a` shows resolved problems.

**Policies view** (`p`). What the app's policies make of it, as the latest
report said: each finding (a policy that can't be read, or something that
breaks one) with its policy and subject, and the selected one as the daemon
rendered it, with its source. Policies never fail the run, so a finding is a
warning, never a problem: while there are any, a banner above the body counts
them (`▲ 2 policy findings, 1 blocking … view p`), and a report that clears
them is narrated once (`✓ policies: all 4 hold`). `⏎` opens the finding's
file, `c` copies it.

**Trace inspector** (`⏎` on a request). The request's outcome, then its trace as a
span waterfall with the selected span's attributes below. A row names its
service where it differs from its parent's (a gateway's span, the service its
request is for); a query is named by its summary
(`SELECT greetings`), its text in its attributes. Without a trace it
shows what the feed knows. The trace is read again every 500ms while it is
incomplete or its request ended under 2s ago, for up to 30s after it was asked
for; each answer replaces the waterfall in place, keeping the selected row.
A span whose parent the trace doesn't have stands at the margin marked `⋯`,
in start order among the roots; its details name the missing parent. `r`
replays the request through the gateway, `c` copies it as `curl`, `o`
opens the span's source location.

## Keymap

- Feed: `↑↓`/`jk` select a request or startup (with alt or cmd: the oldest / newest) · `⏎` trace · `PgUp`/`PgDn` scroll · `G`/`End`/`esc`
  back to the tail · `e` errors · `f` level filter (`all` → `≥info` → `≥warn` →
  `≥error` → `everything`) · `z` startup output · `w` warm cold services · `tab` fold/unfold the selected
  request or startup, `←`/`→` (`h`/`l`) fold / unfold it
- In any view, `?` shows the shortcuts and `esc` returns. Ctrl+C stops a run
  this terminal started if nobody else needs it. A second interrupt exits
  without waiting. `q` keeps the app running in the background. When joining
  an existing run, both Ctrl+C and `q` leave it running.
- Errors: `↑↓` · `⏎`/`o` open in editor · `r` retry · `c` copy · `a` resolved ·
  `x` expand · `esc`
- Inspector: `↑↓` span · `r` replay · `c` copy as curl · `o` open source · `⏎`
  refetch · `esc`
- Mouse: in the feed the wheel scrolls without moving the selection, a click
  on a URL opens it in the browser, a click elsewhere selects the request or
  startup under it, and a click on the selected one's
  header (the line with its chevron) folds or unfolds it. Dragging selects
  text, which is copied when the button is let go (with `pbcopy` on a Mac
  that isn't reached over SSH, else OSC 52); a click acts on release, so a
  drag never selects or folds. Elsewhere the wheel is `↑↓`. URLs are
  underlined and are hyperlinks (OSC 8) too — a wrapped URL is the whole URL
  on each of its rows. Most terminals hand every click to the TUI while it has
  the mouse, cmd-click included, which is why it opens URLs itself; a terminal
  that lets a modifier-click past opens the hyperlink wherever it is running,
  which is what works over SSH, where the TUI leaves URLs alone. The mouse is captured, so the terminal's own text selection
  needs a modifier held (shift, or option).

## Non-TTY, `--ui=plain`, `--json`, `encore logs`

The same event stream, printed instead of drawn (ADR 0003):

```
12:04:28.911 GET    /users/me               200   12ms  users

12:04:31.204 POST   /orders                             orders  trace 4f2a91c0
12:04:31.206 │ INFO  creating order  user=55
12:04:31.210 │ CALL  billing POST /charge
12:04:31.281 │ │ ERROR billing insufficient funds
12:04:31.281 │ └ 402 71ms
12:04:31.292 └ 500 88ms

12:04:31.230 GET    /orders/1122            404    4ms  orders
```

`--json` prints the records themselves. `encore logs [ENTRY] [--errors] [--svc S]
[--since 5m] [--run N] [--json] [--all]` reads a run back from the app's
telemetry store and prints the entries that match, whole.

## Deferred / open

- **Logs from plain frameworks** (express, hono, net/http) carry no trace id: the
  SDK only knows the request when the log call is handed one. Such a line nests
  only by the single-in-flight-request guess. Instrumenting the frameworks (a TS
  `diagnostics_channel` hook, a Go `net/http` wrapper, the FFI to pass a span)
  is the fix.
- **Calls nest only when the caller sends `traceparent`.** Generated clients and
  the SDKs' HTTP helpers would need to propagate it.
- **A cron job's run is told apart by its headers alone**: the proxy feeds a
  request as `CRON` when it carries the platform's `x-encore-cron-*` headers,
  as `encore cron trigger` sends it, and by its path rather than the job's name. A
  plain request for a job's path is fed as HTTP.
- **Database starts are charged by a guess** — the oldest in-flight request of a
  service that uses the database — since a connection doesn't say whose it is.
- **A late TUI starts with an empty feed.** A client that attaches to a run
  already going is told how things stand — units, problems, requests in flight
  — and follows from there. It could page back through the store to fill the
  feed with what it missed; it does not yet.
- **Log search**, **ANSI in unit output** — as before.
- **`encore test`** — designed (same visual language), not built.
