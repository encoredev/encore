# Plain output is NDJSON ordered by entry, the way redo orders a build log

When `encore run` is not drawing the TUI it writes **records**: one JSON object
per line, each naming the **entry** it belongs to (a request and what it caused,
a service's startup, a reload), its depth in that entry's tree, and its true
timestamp. Records are written *already ordered* so that entries never
interleave: entries appear in the order they began, the oldest unfinished one
streams live, and everything that began after it is held back until it is done.
The text a person reads — the default off a terminal, and `--ui=plain` — is a
formatter over that same stream, and `--json` prints the stream itself.
`encore logs` reads the daemon's telemetry store (workspace ADR 0001) and runs
the stored events through the same serializer and formatter.

The ordering follows apenwarr's "redo, buildroot, and serializing parallel
logs" (<https://apenwarr.ca/log/20181106>), adapted from a build to a server.

**Why:** non-TUI output is read by both humans and agents, and shuffled log
lines from concurrent requests are unusable without reassembly. Ordering by
entry makes the stream directly readable and lets tools like
`jq 'select(.entry == "req/4f2a91c0")'` extract a complete request without
knowing anything about traces. NDJSON is the base and formatted text the
derivative so there is exactly one implementation of the ordering.

## Adaptations for a server

- **Hold budget.** Unlike build targets, server requests may stay open
  indefinitely (streams, WebSockets, slow exports). An entry that holds up
  later entries for more than a second steps aside: a `still_running` record
  marks the spot, later entries flush, and subsequent output from the slow
  entry prints as a `continued` block led by a copy of its opening record.
- **Linger and settle.** An entry's opening record is held briefly (150ms) so
  fast requests print as one line, and a finished entry stays open briefly
  (50ms) for trailing process log lines arriving through pipes after the proxy
  sees the response.
- **Timestamps are never rewritten.** Only output order changes; a held entry
  prints with the time it actually began.

## Considered alternatives

- **Arrival order with a `seq` field**: pushes reassembly onto every consumer.
- **Buffer every entry until completion with no live head**: a single
  long-lived request would block all output.
- **NDJSON by default off a TTY**: piping `encore run` to a file or pager
  should stay human-readable; `--json` is one flag away.

## Consequences

- Output is delayed by up to the linger for fast requests and up to the hold
  budget behind slow ones.
- "Entry" is deliberately distinct from procmgr's "unit" (a process).
- The NDJSON record schema is a public interface depended on by scripts and
  agents; changing field meanings is a breaking change.
