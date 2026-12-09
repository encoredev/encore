# Encore log format

A log record as one line of JSON, printed on stdout or stderr. Encore's log collector reads every line a process prints; a line in this format is parsed in full (time, severity, body, attributes, span), so its record is correlated to its trace. Any program may print it, with or without Encore's libraries.

## Lines

- One JSON object per line, UTF-8, terminated by `\n` (a `\r` before it is ignored). A record never spans lines.
- Any other line is a record with the text as body and no severity.

There is no marker: every JSON object line is read under this format, whatever printed it. A field the line does not hold is left unset; nothing is inferred from other keys.

## Reserved keys

All optional.

| Key | Value | Field |
|---|---|---|
| `time` | RFC 3339 string, any offset, up to nanosecond precision | time the record was made |
| `level` | `trace`, `debug`, `info`, `warn`, `error`, or `fatal`, any case; or an OpenTelemetry severity number, an integer 1–24 | severity |
| `message` | string, including `""` | body |
| `logger` | string | instrumentation scope (logger name) |
| `trace_id` | 32 lowercase hex digits, not all zero | trace id |
| `span_id` | 16 lowercase hex digits, not all zero | span id |
| `sampled` | boolean | the trace's sampled flag |
| `service.name` | string | the process the record comes from |

`trace_id` and `span_id` are valid only together, both valid; `sampled` only with them, written when the flag is known. A severity number stands for its range: 1–4 trace, 5–8 debug, 9–12 info, 13–16 warn, 17–20 error, 21–24 fatal. Encore writes `time` in UTC with as many fractional digits as it needs, and `level` lowercase. Keys may come in any order; Encore writes the reserved keys first, in this table's order, then attributes sorted by name.

A missing `message` stays omitted on JSON output; an explicit empty string is written as `"message":""`.

## Invalid values

A reserved key whose value is not valid for it (a `trace_id` that is not 32 lowercase hex digits, an unknown `level`, an unparseable `time`, a `message` that is not a string, a `span_id` without a `trace_id`) is not read as its field. It is kept as the attribute `raw.<key>` with its original value, e.g. `raw.trace_id`. When the line already has that key, `raw.` is prepended again until the name is free (`raw.raw.trace_id`). A record's fields hold only valid values.

## Attributes

Every other key is an attribute, its value keeping its JSON type (string, number, boolean, null, array, object). Attribute names follow OpenTelemetry semantic conventions where one applies:

| Attribute | Value |
|---|---|
| `exception.type` | string: the exception's type, e.g. `ValueError` |
| `exception.message` | string |
| `exception.stacktrace` | string: the stack trace in the language's native format, frames separated by `\n` |
| `code.function.name` | string: the calling function's fully qualified name |
| `code.file.path` | string |
| `code.line.number` | integer |
| `code.column.number` | integer |
| `encore.runtime.target` | string: the runtime module a line of the Encore runtime's own comes from, e.g. `encore_sdk_core::postgres`; SDK diagnostics use `encore.runtime` and platform diagnostics use `encore.platform.*` |

These names are the `encore.log` attribute group of Encore's semantic convention registry (`crates/encore_telemetry/semconv/model/cloud/logs.yaml`), which generates the constants the encoders use. A record is an exception when it has `exception.*` attributes. The caller is described with `code.*` attributes; there is no `caller` key.

## Collisions

A program may print this format with or without Encore's libraries; only values are checked, never who wrote them. A key with a reserved name and a valid value is that field. So when an encoder writes a record with an attribute named like a reserved key, the attribute's value, if valid for the key, is written under the key in place of the record's field; if invalid, it is written as `raw.<key>`, as a parser keeps it. `trace_id` and `span_id` replace their half of the record's span, or make a span together when the record has none; `sampled` needs a span. Either way the line reads back as the record the encoder meant.

## Examples

```json
{"time":"2024-05-01T12:00:00.123456Z","level":"info","message":"user created","logger":"users","trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","sampled":true,"service.name":"users","user.id":42}
{"time":"2024-05-01T12:00:01Z","level":"error","message":"charge failed","exception.type":"CardError","exception.message":"card declined","exception.stacktrace":"Traceback (most recent call last):\n  File \"billing.py\", line 12, in charge\nCardError: card declined","code.function.name":"billing.charge","code.file.path":"billing.py","code.line.number":12}
{"level":17,"message":"minimal"}
```

The line

```json
{"level":"loud","message":"m","trace_id":"zz","span_id":"00f067aa0ba902b7"}
```

is the record with body `m`, no severity, no span, and the attributes `raw.level` (`"loud"`), `raw.trace_id` (`"zz"`), and `raw.span_id` (`"00f067aa0ba902b7"`). A line from another logger,

```json
{"level":30,"time":1714564800000,"msg":"hi"}
```

is the record with no body, no severity, no time of its own, and the attributes `raw.level` (`30`), `raw.time`, and `msg`.

## Cloud Logging

On GCP the log collector re-emits records with Cloud Logging's [special JSON fields](https://cloud.google.com/logging/docs/structured-logging#special-payload-fields) (`severity`, `logging.googleapis.com/trace`, `…/spanId`, `…/trace_sampled`, `…/labels`, `stack_trace`) instead of this format. That output is for Cloud Logging only; programs print this format. A line in it read back is an ordinary JSON object: its Cloud Logging keys are attributes.
