-- The `http.route` of each trace's gateway root: the route it matched; empty
-- without one, and for traces stored before.
ALTER TABLE trace_summaries ADD COLUMN route TEXT NOT NULL DEFAULT '';

-- Pages of the newest traces, keyed by start and then id.
CREATE INDEX trace_summaries_page ON trace_summaries (started_at_unix_nanos DESC, trace_id DESC);
