-- One row per series: a metric stream's attribute set with points stored,
-- so listing series does not read every point.
CREATE TABLE metric_series (
    metric_id INTEGER NOT NULL REFERENCES metrics (id),
    -- As `metric_points.attributes`.
    attributes BLOB NOT NULL,
    PRIMARY KEY (metric_id, attributes)
) WITHOUT ROWID;

INSERT INTO metric_series (metric_id, attributes)
    SELECT DISTINCT metric_id, attributes FROM metric_points;
