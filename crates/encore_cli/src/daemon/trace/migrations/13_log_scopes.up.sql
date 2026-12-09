-- A line's instrumentation scope name: the name of the logger that wrote it;
-- empty for none, and in the rows the column is added to.
ALTER TABLE logs ADD COLUMN scope TEXT NOT NULL DEFAULT '';
