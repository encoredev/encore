-- Each cache call a span records, kept beside the span so that an app's
-- calls on its caches can be listed without decoding every span. Filled as
-- spans are stored: not for those stored before.
CREATE TABLE cache_calls (
    trace_id BLOB NOT NULL,
    span_id BLOB NOT NULL,
    -- The span's place in the store's sequence: the order calls are listed
    -- and paged in.
    seq INTEGER NOT NULL,
    workspace TEXT NOT NULL DEFAULT '',
    start_unix_nanos INTEGER NOT NULL,
    -- encore.cache.operation, encore.cache.key and encore.cache.result.
    operation TEXT NOT NULL,
    key TEXT NOT NULL,
    result TEXT NOT NULL,
    PRIMARY KEY (trace_id, span_id)
);

CREATE INDEX cache_calls_seq ON cache_calls (seq);
