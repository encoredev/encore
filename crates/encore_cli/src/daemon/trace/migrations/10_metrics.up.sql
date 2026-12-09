-- One row per metric stream: a metric as one instrumentation scope of one
-- resource reports it, from one checkout. `resource` and `scope` are an
-- encoded OTLP `ResourceMetrics` and `ScopeMetrics` without their children;
-- the other columns repeat what queries read.
CREATE TABLE metrics (
    id INTEGER PRIMARY KEY,
    workspace TEXT NOT NULL,
    resource BLOB NOT NULL,
    scope BLOB NOT NULL,
    -- The resource's `service.name`, or empty.
    service_name TEXT NOT NULL,
    scope_name TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    unit TEXT NOT NULL,
    -- Which of OTLP `Metric.data`: 1 gauge, 2 sum, 3 histogram, 4
    -- exponential histogram, 5 summary.
    kind INTEGER NOT NULL,
    -- OTLP `AggregationTemporality`; 0 for gauges and summaries.
    temporality INTEGER NOT NULL,
    monotonic INTEGER NOT NULL,
    UNIQUE (workspace, resource, scope, name, kind, temporality, monotonic, unit, description)
);

CREATE INDEX metrics_name ON metrics (name);

-- One row per data point. `point` is the encoded OTLP data point of its
-- metric's kind; the other columns repeat what queries read.
CREATE TABLE metric_points (
    id INTEGER PRIMARY KEY,
    metric_id INTEGER NOT NULL REFERENCES metrics (id),
    -- The point's attributes sorted by key, as an encoded OTLP
    -- `KeyValueList`: which series of its metric the point is.
    attributes BLOB NOT NULL,
    start_unix_nanos INTEGER NOT NULL,
    time_unix_nanos INTEGER NOT NULL,
    -- A gauge's or a sum's value.
    value REAL,
    -- A histogram's or a summary's.
    count INTEGER,
    sum REAL,
    min REAL,
    max REAL,
    point BLOB NOT NULL
);

CREATE INDEX metric_points_series ON metric_points (metric_id, attributes, time_unix_nanos);
CREATE INDEX metric_points_time ON metric_points (time_unix_nanos);

-- A point's exemplars: measurements it aggregated, with the span each was
-- made in.
CREATE TABLE metric_exemplars (
    point_id INTEGER NOT NULL REFERENCES metric_points (id),
    time_unix_nanos INTEGER NOT NULL,
    value REAL,
    trace_id BLOB,
    span_id BLOB
);

CREATE INDEX metric_exemplars_point ON metric_exemplars (point_id);
CREATE INDEX metric_exemplars_trace ON metric_exemplars (trace_id) WHERE trace_id IS NOT NULL;
