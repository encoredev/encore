# Encore telemetry conventions

- [Cloud](model/cloud/) describes built-in telemetry that deployed apps can emit, including optional fields.
- [Local](model/local/) adds daemon, browser, and system-test conventions. Local runs also use the cloud conventions.

This registry describes the target attribution contract; some emitters still use legacy scopes and resource identities.

The model’s `encore.scope.name` and `encore.scope.names` annotations describe OTLP scope metadata, not record attributes. Encore-owned telemetry uses `encore.runtime` for platform instrumentation and `encore.sdk` for in-process SDK instrumentation. User instrumentation keeps its own scope. Resources identify the process, except that process metrics identify the measured process.

`weaver.sh check` validates the cloud registry and the combined model. `generate` and `verify` use the combined model for the Rust constants.
