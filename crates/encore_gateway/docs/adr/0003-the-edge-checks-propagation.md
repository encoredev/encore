# The edge checks that services propagate their requests' context

A service that drops its request's context on the way to a client loses the
trace and the Request Context (parser ADR 0009) of every call it makes, and
nothing fails: traces fall apart, and the called service sees no user. We
decided Encore's edge marks every request it hands a service, and the egress
endpoint checks every call a service makes for the mark, when the runtime
config's `Telemetry.check_propagation` says so: on in local runs and
non-production environments, off in production.

## The mark

Wherever Encore hands a service a request — the container's edge, a gateway,
the external listener for a verified call, egress for a call to a service
beside it, and locally the daemon's gateways and runtime proxy — it sets its
own `tracestate` entry, `encore=r`, or `encore=rc` when the request carries
Request Context fields, replacing any `encore` entry the request came with. A
span's children inherit its `tracestate`, and every SDK's W3C propagator sends
it on, so a service that carries its request's context through to its client
sends the mark back. The SDK core sets it on the span of each Pub/Sub message
it hands a handler, so calls made while handling one are marked too.

## The check

Egress, and locally the runtime proxy's calls listener, classify each call.
What reaches a service from outside the app — at an entry gateway, or locally
at the app port — starts its request's context, and is not judged (workspace
ADR 0011):

| The call carries | Verdict |
|---|---|
| no `traceparent` | `untraced`: the client is not instrumented |
| a `traceparent` without the mark | `detached`: the call started a trace of its own; the context was dropped between handler and client |
| `encore=rc`, and no Request Context field | `context_dropped`: the trace propagates, the fields do not; the client does not inject them |
| the mark, and fields where it says `c` | propagated |

A call is never refused for its verdict. The edge reports one:

- as a warning, once per caller, callee, path and verdict, then at most every
  ten minutes with a count;
- as a counter, `encore.propagation.broken`, by verdict (`encore.propagation`),
  under the callee's resource;
- on the call's span, as `encore.propagation`, where the call has one here;
- locally, as a daemon observation — a log record named
  `encore.propagation.broken`, with the verdict, the callee (`encore.callee`),
  the caller when the call names one (`encore.caller`), the method and path,
  and the count (`encore.occurrences`) — which the run feed shows as a warning
  and the MCP server's `propagation` tool lists, aggregated, with each
  verdict's fix, for agents debugging an app.

## Why

- **Cheap and off where it costs**: one `tracestate` entry per request and a
  header check per call, none at all with the switch off.
- **It finds the failure Request Context invites**: an app that wraps its
  clients for tracing sees whole traces, and nothing tells it that its fields
  are missing; `context_dropped` does.
- **It never fails a call**: work outside any request — at startup, in a
  background loop — is flagged too, and must keep working.

## Considered Options

- **Refusing calls without the mark**: rejected, for that last reason.
- **Comparing the fields a call carries with its request's**: rejected; it
  needs per-request state, and a service may set or clear a field on purpose.

## Consequences

- A trace the edge starts has a `tracestate` of `encore=r` where it had none.
- Calls made outside any request are reported. If that proves noisy, an SDK
  helper starting a deliberately detached root span (`encore=d`), which egress
  accepts, is the remedy; it is not built until needed.
