-- One row per payload event the trace collector delivered: captured content
-- (a message, a request or response body) of a span, following its trace's
-- sampling decision. Kept apart from `logs`, which is what the app did: a
-- payload event belongs to its trace and goes with it. `time_unix_nanos` is
-- the record's time, else its observed time; `record` is the encoded OTLP
-- `LogRecord`. Resources are shared with spans.
CREATE TABLE payload_events (
    id INTEGER PRIMARY KEY,
    trace_id BLOB NOT NULL,
    span_id BLOB,
    seq INTEGER NOT NULL,
    resource_id INTEGER NOT NULL REFERENCES resources (id),
    time_unix_nanos INTEGER NOT NULL,
    record BLOB NOT NULL
);

CREATE INDEX payload_events_trace ON payload_events (trace_id, time_unix_nanos);
CREATE INDEX payload_events_time ON payload_events (time_unix_nanos);
