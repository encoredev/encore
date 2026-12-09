CREATE TABLE IF NOT EXISTS trace_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    trace_id BLOB NOT NULL,
    span_id INTEGER NOT NULL,
    ts_unix_nanos INTEGER NOT NULL,
    event BLOB NOT NULL
);

CREATE INDEX IF NOT EXISTS trace_events_trace ON trace_events (trace_id, seq);

CREATE TABLE IF NOT EXISTS trace_summaries (
    trace_id BLOB PRIMARY KEY,
    app_id TEXT NOT NULL,
    started_at_unix_nanos INTEGER NOT NULL,
    duration_nanos INTEGER,
    root_name TEXT,
    is_error INTEGER NOT NULL DEFAULT 0,
    span_count INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS trace_summaries_started
    ON trace_summaries (started_at_unix_nanos DESC);
