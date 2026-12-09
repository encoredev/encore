-- The `http.response.status_code` of each trace's root; 0 without one, and in
-- the rows the column is added to.
ALTER TABLE trace_summaries ADD COLUMN status_code INTEGER NOT NULL DEFAULT 0;
