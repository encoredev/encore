ALTER TABLE trace_summaries ADD COLUMN in_progress_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE spans ADD COLUMN state INTEGER NOT NULL DEFAULT 1;
CREATE INDEX spans_in_progress ON spans (resource_id) WHERE state = 0;
