DROP INDEX IF EXISTS trace_summaries_started;
DROP TABLE IF EXISTS trace_summaries;
DROP INDEX IF EXISTS trace_events_trace;
DROP TABLE IF EXISTS trace_events;

-- One row per distinct resource + instrumentation scope pair. `resource` is an
-- encoded `ResourceSpans` and `scope` an encoded `ScopeSpans`, both without
-- children, so schema URLs are kept.
CREATE TABLE resources (
    id INTEGER PRIMARY KEY,
    resource BLOB NOT NULL,
    scope BLOB NOT NULL,
    service_name TEXT NOT NULL,
    UNIQUE (resource, scope)
);

CREATE INDEX resources_service ON resources (service_name);

-- One row per span. `state`: 0 in progress, 1 finished, 2 aborted.
CREATE TABLE spans (
    trace_id BLOB NOT NULL,
    span_id BLOB NOT NULL,
    parent_span_id BLOB,
    seq INTEGER NOT NULL,
    resource_id INTEGER NOT NULL REFERENCES resources (id),
    name TEXT NOT NULL,
    kind INTEGER NOT NULL,
    start_unix_nanos INTEGER NOT NULL,
    end_unix_nanos INTEGER,
    status_code INTEGER NOT NULL,
    state INTEGER NOT NULL,
    span BLOB NOT NULL,
    PRIMARY KEY (trace_id, span_id)
);

CREATE INDEX spans_in_progress ON spans (resource_id) WHERE state = 0;

CREATE TABLE trace_summaries (
    trace_id BLOB PRIMARY KEY,
    service_name TEXT NOT NULL,
    root_name TEXT NOT NULL,
    started_at_unix_nanos INTEGER NOT NULL,
    duration_nanos INTEGER,
    is_error INTEGER NOT NULL,
    span_count INTEGER NOT NULL,
    in_progress_count INTEGER NOT NULL
);

CREATE INDEX trace_summaries_started ON trace_summaries (started_at_unix_nanos DESC);
