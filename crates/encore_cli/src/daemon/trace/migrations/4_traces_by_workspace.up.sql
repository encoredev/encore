-- The checkout each trace is from, as each log record says its own. Two
-- checkouts that share an infra namespace share this database, and neither
-- wants the other's traces: not to list them, nor to have them cleared away.
-- A span is the workspace's whose collector received it, and a trace is the
-- workspace of its root span.
ALTER TABLE spans ADD COLUMN workspace TEXT NOT NULL DEFAULT '';
ALTER TABLE trace_summaries ADD COLUMN workspace TEXT NOT NULL DEFAULT '';

-- What was stored before is the workspace's whose records name the same
-- trace. A trace no record names stays the empty workspace's: anyone's to
-- read, and nobody's to clear.
UPDATE spans SET workspace = COALESCE(
    (SELECT logs.workspace FROM logs WHERE logs.trace_id = spans.trace_id LIMIT 1),
    ''
);
UPDATE trace_summaries SET workspace = COALESCE(
    (SELECT spans.workspace FROM spans
     WHERE spans.trace_id = trace_summaries.trace_id AND spans.workspace != ''
     LIMIT 1),
    ''
);

CREATE INDEX trace_summaries_workspace ON trace_summaries (workspace, started_at_unix_nanos DESC);
