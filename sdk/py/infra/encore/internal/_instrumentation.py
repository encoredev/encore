"""Scope and logger for Encore SDK instrumentation."""

import logging

SDK_SCOPE = "encore.sdk"

# The log encoder uses this marker to distinguish SDK diagnostics from app logs.
RUNTIME_TARGET_ATTR = "_encore_runtime_target"


def sdk_logger(target: str) -> logging.LoggerAdapter:
    """Keep the module's logging configuration and mark its records as SDK diagnostics."""
    return logging.LoggerAdapter(
        logging.getLogger(target), {RUNTIME_TARGET_ATTR: target}
    )
