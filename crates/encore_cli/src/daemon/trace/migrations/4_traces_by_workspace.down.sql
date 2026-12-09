DROP INDEX IF EXISTS trace_summaries_workspace;
ALTER TABLE trace_summaries DROP COLUMN workspace;
ALTER TABLE spans DROP COLUMN workspace;
