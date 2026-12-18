//! Logging for a host that prints through the core: its records, and the
//! runtime's own lines, printed by the core's console writer (see
//! [`crate::log::console`]) on stderr in the Encore log format.

use std::ffi::c_int;

use super::abi::{EncoreBytesRef, bytes};
use crate::telemetry::context::CONTEXT_BYTES_LEN;

/// Prints the runtime's own log lines from now on, with up to 256
/// ([`crate::log::PENDING_CAPACITY`]) logged before. Installs the runtime's
/// global logger if no runtime has. Needs no runtime.
#[unsafe(no_mangle)]
pub extern "C" fn encore_log_print_runtime_lines() {
    super::ensure_initialized();
    crate::log::console::print_runtime_lines();
}

/// 1 if the console prints records, 0 if disabled by ENCORE_LOG_FORMAT
/// or ENCORE_NOLOG. Fixed on first use and safe to cache. Needs no runtime.
#[unsafe(no_mangle)]
pub extern "C" fn encore_log_enabled() -> c_int {
    c_int::from(crate::log::console::enabled())
}

/// One log record for [`encore_log_emit`]. Strings are UTF-8, invalid
/// sequences replaced; an empty one (`{NULL, 0}` included) is none. Passed
/// by value, so its pointers may be a cgo caller's Go memory.
#[repr(C)]
pub struct EncoreLogRecord {
    /// The OpenTelemetry severity number, 1–24; 0: none.
    pub level: u8,
    /// When the record was made; 0: now.
    pub time_unix_nanos: u64,
    pub message: EncoreBytesRef,
    /// The logger name.
    pub logger: EncoreBytesRef,
    /// The record's span, 25 bytes (trace id, span id, flags), or NULL.
    pub span_ctx: *const u8,
    /// The exception's type.
    pub exception_type: EncoreBytesRef,
    /// The exception's message.
    pub exception_message: EncoreBytesRef,
    /// The stack trace in the language's native format.
    pub exception_stacktrace: EncoreBytesRef,
    /// The calling function's fully qualified name.
    pub code_function: EncoreBytesRef,
    /// The caller's source file.
    pub code_file: EncoreBytesRef,
    /// The caller's line; 0: none.
    pub code_line: u32,
    /// The caller's column; 0: none.
    pub code_column: u32,
    /// The runtime module a line of the runtime's own comes from. Such a
    /// line logs under the runtime's logger, in place of `logger`.
    pub runtime_target: EncoreBytesRef,
    /// A JSON object of the user's attributes, values keeping their JSON
    /// types. Anything else is the string attribute `raw.attributes`.
    pub attrs_json: EncoreBytesRef,
}

/// Prints `record` as a line in the Encore log format, on the calling
/// thread.
///
/// The record's fields are written under the format's keys and the
/// semantic conventions'. A user attribute named like a reserved key is
/// that field when valid, `raw.<key>` otherwise; one named like a key of
/// the record's own fields is `raw.<key>`. `ENCORE_LOG_FORMAT` and
/// `ENCORE_NOLOG` choose the format, as for Rust programs. Never fails.
/// Needs no runtime; safe from any thread.
///
/// # Safety
/// Each of `record`'s byte refs must point to its length's readable bytes
/// (or be NULL with length 0), and `span_ctx` to 25 or be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_log_emit(record: EncoreLogRecord) {
    let r = &record;
    let b = |s: &EncoreBytesRef| bytes(s.data, s.len);
    crate::log::console::emit(&crate::log::HostRecord {
        level: r.level,
        time_unix_nanos: r.time_unix_nanos,
        message: Some(b(&r.message)),
        logger: b(&r.logger),
        span_ctx: (!r.span_ctx.is_null()).then(|| bytes(r.span_ctx, CONTEXT_BYTES_LEN)),
        exception_type: b(&r.exception_type),
        exception_message: b(&r.exception_message),
        exception_stacktrace: b(&r.exception_stacktrace),
        code_function: b(&r.code_function),
        code_file: b(&r.code_file),
        code_line: r.code_line,
        code_column: r.code_column,
        runtime_target: b(&r.runtime_target),
        attrs_json: b(&r.attrs_json),
    });
}
