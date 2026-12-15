-- The spans used to display a request. A NULL root marks a summary written
-- before these IDs were stored. A NULL handler uses the root itself.
ALTER TABLE trace_summaries ADD COLUMN root_span_id BLOB;
ALTER TABLE trace_summaries ADD COLUMN handler_span_id BLOB;
ALTER TABLE trace_summaries ADD COLUMN call_span_id BLOB;
