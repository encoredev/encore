//! The Encore log format's reserved keys, and the Cloud Logging keys of the
//! `gcp` encoder.

pub(crate) const TIME: &str = "time";
pub(crate) const LEVEL: &str = "level";
pub(crate) const MESSAGE: &str = "message";
pub(crate) const LOGGER: &str = "logger";
pub(crate) const TRACE_ID: &str = "trace_id";
pub(crate) const SPAN_ID: &str = "span_id";
pub(crate) const SAMPLED: &str = "sampled";
pub(crate) const SERVICE: &str = crate::semconv::attr::SERVICE_NAME;

/// Keys read as the record's fields.
pub(crate) const RESERVED: &[&str] = &[
    TIME, LEVEL, MESSAGE, LOGGER, TRACE_ID, SPAN_ID, SAMPLED, SERVICE,
];

pub(crate) const GCP_SEVERITY: &str = "severity";
pub(crate) const GCP_TRACE: &str = "logging.googleapis.com/trace";
pub(crate) const GCP_SPAN_ID: &str = "logging.googleapis.com/spanId";
pub(crate) const GCP_TRACE_SAMPLED: &str = "logging.googleapis.com/trace_sampled";
pub(crate) const GCP_LABELS: &str = "logging.googleapis.com/labels";
/// Where Error Reporting reads a stack trace: `exception.stacktrace` in
/// `gcp`.
pub(crate) const GCP_STACK_TRACE: &str = "stack_trace";

/// `raw.<key>`, `raw.` prepended again while `taken`.
pub(crate) fn raw(key: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut out = format!("raw.{key}");
    while taken(&out) {
        out.insert_str(0, "raw.");
    }
    out
}
