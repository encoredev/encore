# OTLP protos

Vendored from [opentelemetry-proto](https://github.com/open-telemetry/opentelemetry-proto)
`v1.5.0` (the release `opentelemetry-proto` 0.29 generates from). Compiled into
`crates/encore_telemetry/src/otlp/generated`.

Only the signals in use: `common`, `resource`, `trace`, `logs`, `metrics` and
their `collector` services. No `profiles`.

To update, copy the same files from the new tag and rebuild:

```sh
tag=v1.5.0
for f in common/v1/common.proto resource/v1/resource.proto trace/v1/trace.proto \
  logs/v1/logs.proto metrics/v1/metrics.proto \
  collector/trace/v1/trace_service.proto collector/logs/v1/logs_service.proto \
  collector/metrics/v1/metrics_service.proto; do
  curl -fsSL "https://raw.githubusercontent.com/open-telemetry/opentelemetry-proto/$tag/opentelemetry/proto/$f" \
    -o "opentelemetry/proto/$f"
done
```
