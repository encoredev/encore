-- One row per log line or daemon event. `record` is an encoded OTLP
-- `LogRecord`; a record with an event name is a daemon event (a unit changing
-- state, a request passing the proxy, a reload), one without is a line a
-- service logged. The other columns repeat what queries filter on.
CREATE TABLE logs (
    seq INTEGER PRIMARY KEY,
    -- The checkout the record is from. Two checkouts that share an infra
    -- namespace share this database, and neither wants the other's records.
    workspace TEXT NOT NULL,
    time_unix_nanos INTEGER NOT NULL,
    severity INTEGER NOT NULL,
    event_name TEXT NOT NULL,
    service TEXT NOT NULL,
    trace_id BLOB,
    span_id BLOB,
    -- The entry the record belongs to (`req/4f2a91c0`), or empty.
    entry TEXT NOT NULL,
    -- The line or a one-line summary of the event, for text search.
    body TEXT NOT NULL,
    record BLOB NOT NULL
);

CREATE INDEX logs_entry ON logs (entry, seq) WHERE entry != '';
CREATE INDEX logs_event ON logs (event_name, seq) WHERE event_name != '';
CREATE INDEX logs_trace ON logs (trace_id, seq) WHERE trace_id IS NOT NULL;
CREATE INDEX logs_time ON logs (time_unix_nanos);

CREATE INDEX spans_seq ON spans (seq);

-- The last sequence number handed out, across spans and logs. A row of its
-- own, because the tables it numbers lose their newest rows too (a retracted
-- trace), and a number must never be handed out twice.
CREATE TABLE seq (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last INTEGER NOT NULL
);

INSERT INTO seq (id, last) SELECT 1, COALESCE(MAX(seq), 0) FROM spans;
