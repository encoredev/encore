-- Spans are stored once their trace is kept, finished. A trace stored with
-- spans in progress or aborted goes whole, payload events included, and so
-- does the state that told spans apart.
DELETE FROM payload_events
WHERE trace_id IN (SELECT trace_id FROM spans WHERE state != 1);
DELETE FROM trace_summaries
WHERE trace_id IN (SELECT trace_id FROM spans WHERE state != 1);
DELETE FROM spans
WHERE trace_id IN (SELECT trace_id FROM spans WHERE state != 1);

DROP INDEX IF EXISTS spans_in_progress;
ALTER TABLE spans DROP COLUMN state;
ALTER TABLE trace_summaries DROP COLUMN in_progress_count;
