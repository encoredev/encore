# grpc-clients

The gRPC clients Encore generates, in every language, against the gRPC servers
apps are written with. One service, [`Conformance`](proto/conformance/v1/conformance.proto),
is served by each reference server; one driver per language calls it with the
client Encore generates for it, and prints what happened as a transcript. Every
language is held to the same [`expected.txt`](expected.txt): a client that
encodes, decodes, streams, times out or fails differently from the others fails
its test.

The clients speak the gRPC protocol over HTTP/2: h2c (prior knowledge) to an
`http://` base URL, TLS with ALPN `h2` to an `https://` one.

## Layout

- `proto/`: what the clients are generated from. `presence.proto` is proto2, for
  fields with defaults and explicit presence.
- `servers/`: the reference servers. `go/` is one binary serving with either
  grpc-go or connect-go; `rs/` serves with tonic. They implement the behaviour
  below and nothing else.
- `go/`, `ts/`, `py/`, `rs/`: the drivers, each with its generated client
  checked in under `encore_gen/` as the daemon lays it out.
  `cargo test -p encore-clientgen --test conformance_fixture` keeps those what
  the generators write (`ENCORE_UPDATE_FIXTURES=1` rewrites them).
- `runner/`: the test that starts the servers, runs each driver against each
  target, and compares the transcripts with `expected.txt`.

## Targets

A driver is run once per target, and its transcript for each target is put
under a `== <target> ==` heading, in this order:

| Target | What answers |
|---|---|
| `grpc-go h2c`, `grpc-go tls` | grpc-go |
| `connect-go h2c`, `connect-go tls` | connect-go, which also speaks the Connect protocol |
| `tonic h2c`, `tonic tls` | tonic |
| `reset` | a TCP listener that resets every connection it accepts |
| `http502` | an HTTP/1.1 server answering every request `502 Bad Gateway`, `text/plain` |
| `silent` | a TCP listener that accepts connections and never writes |

The TLS servers present a certificate for `localhost` and `127.0.0.1`, signed by
a CA the runner makes for the run.

## Running a driver

The runner starts each driver with:

- `CONFORMANCE_TARGET`: the target's name, as in the table.
- `CONFORMANCE_URL`: its base URL, which the driver makes the base URL service
  discovery gives the service `conformance`, so that its calls are calls to one
  of the app's own services (and carry the trace and Request Context).
- `CONFORMANCE_CA`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`: the CA's
  certificate, as a PEM file.

It prints the target's transcript on stdout, one line per case, and nothing
else there. A case that fails unexpectedly prints its error as below and the
driver goes on with the next.

## The transcript

Each line is `<case>: <result>`. A result is one of:

- **A message**: its JSON in the proto3 JSON mapping (as `protojson` writes it:
  lowerCamel names, unpopulated fields left out, 64-bit integers as strings,
  `NaN`, `Infinity` and `-Infinity` as strings, bytes as standard base64 with
  padding, enums by name), with the keys of every object sorted by code point
  and no whitespace. An enum value the client's schema doesn't have is its
  number. An `Any` of a type the client cannot resolve is
  `{"@type":"<type url>","value":"<base64 of its bytes>"}`. If the message holds
  fields its schema doesn't have, the line goes on with ` unknown=[<their
  numbers, ascending>]`.
- **An error**: `error <code>`, the gRPC status code's name in lower snake case
  (`not_found`, `deadline_exceeded`, …). Where a case says so, the message and
  details follow.
- **A case's own form**, as below.

A case with a deadline checks that the call returned within 2 seconds; if it
did not, its result is `too slow (<milliseconds>ms)`.

## The cases

For each of the six server targets:

| Case | The call | Result |
|---|---|---|
| `echo.scalars` | `Echo` with `d` 1.5, `f` -2.25, `i64` 9007199254740993, `u64` 18446744073709551615, `s64` -9007199254740993, `x64` 18446744073709551614, `i32` -7, `b` true, `s` "héllo ✓", `raw` bytes 00 ff 10, `color` `COLOR_GREEN`, `opt` 0 | the answer |
| `echo.specials` | `Echo` with `d` NaN, `f` +Infinity, `ds` [-Infinity, NaN, 0.5], `by_flag` {true: "t", false: "f"}, `by_id` {-1: "m", 9007199254740993: "big"} | the answer |
| `echo.collections` | `Echo` with `i64s` [1, -1, 9007199254740993], `colors` [`COLOR_RED`, `COLOR_GREEN`], `items` [{n: 1}, {}], `by_name` {"a": 1, "b": -2}, `item_by_name` {"x": {n: 3}} | the answer |
| `echo.oneof_empty` | `Echo` with `choice_raw` set to empty bytes | the answer |
| `echo.wellknown` | `Echo` with `at` 2026-01-02T03:04:05.5Z, `took` 1.5s, `doc` {"a": [1, "x", null, true], "b": {"c": "d"}}, `any_value` "v", `list` [1, "two"], `packed` an `Any` of `Packed{note: "p"}`, `mask` paths ["a.b", "c"], `maybe_text` "", `maybe_i64` 9007199254740993, `maybe_flag` false, `maybe_raw` bytes "hi", `maybe_d` 0.5 | the answer |
| `echo.names` | `Echo` with `names`, each of its fields set to its own name as written in the proto (`to_string` to "to_string") | the answer |
| `echo.presence` | `Echo` with `defaults` set, its `z` set to 0 and `n` and `s` unset | the answer, then ` n=<n> s=<s>`: the values the client reads for the unset `n` and `s`, their defaults |
| `newer` | `Newer` | the answer |
| `newer.roundtrip` | `Echo` with the message `newer` answered, unchanged | the answer |
| `inspect` | `Inspect`, made with the Request Context field `plan` (a string) set to "pro", within a span, and with the header `x-conformance: yes` | `traceparent=<true\|false> plan=<plan> header=<header>` from the answer |
| `fail` | `Fail` with `code` 5, `message` "nope", `reason` "why" | `error not_found "nope" details=[<each detail's type url><its JSON>, separated by `,`]` |
| `stall` | `Stall` with `stall_ms` 3000, and a timeout of 300ms | `error deadline_exceeded` |
| `count` | `Count` with `n` 3 | the items' `n`, then `end`: `1 2 3 end` |
| `count.fail` | `Count` with `n` 2, `fail_code` 7, and a timeout of 10s | `1 2 error permission_denied` |
| `count.stall` | `Count` with `n` 3, `stall_ms` 3000, and a timeout of 500ms | `1 error deadline_exceeded` |
| `sum` | `Sum` of items 1, 2, 3 and 4 | the answer's `n`: `10` |
| `chat` | `Chat`: for 1, 2 and 3, send the item and wait for its answer before sending the next; then end the requests, and read to the end | the answers' `n`, then `end`: `2 4 6 end` |
| `large` | `Echo` with `s` 262144 times "x" | the length of the answer's `s`: `262144` |

For `reset`, `http502` and `silent`, one case:

| Case | The call | Result |
|---|---|---|
| `echo` | `Echo` with an empty message, and a timeout of 300ms | `reset` and `http502`: `error unavailable`; `silent`: `error deadline_exceeded` |

## The servers

Every reference server serves h2c, or TLS when given a certificate, at the
address it is given, and:

- `Echo` answers the request's bytes as they arrived, undecoded.
- `Newer` answers these bytes, a `Values` from a newer schema: `i32` 1, `color`
  7 (a value this schema lacks), field 99 the string "added" (a field it
  lacks), and `packed` an `Any` of `type.googleapis.com/conformance.v1.Unknown`
  whose value is the bytes `0a 01 78`.
- `Inspect` answers whether the call carried `traceparent`, the Request Context
  field `plan` (header `x-encore-meta-ctx-plan`, base64url of its JSON) decoded,
  and the `x-conformance` header.
- `Fail` fails with the code and message asked for and, if `reason` is set, one
  `conformance.v1.Detail{reason}` in the status's details.
- `Stall` answers after `stall_ms`, having sent nothing before.
- `Count` sends items 1 to `n`, each as it is made, waiting `stall_ms` before
  each item after the first. Then it fails with `fail_code` and the message
  "count failed" if that is set, else ends.
- `Sum` answers the sum once the requests end. `Chat` answers each request as it
  arrives, before the next is read.
- Every answer is compressed with gzip when the call says it accepts gzip.

The tonic server is served through hyper rather than tonic's own transport,
which answers a call past its `grpc-timeout` with `cancelled`: that races the
client's own deadline, and a case's result would depend on which came first.
