# Stable upstream conventions only; Encore domain vocabulary otherwise

Much of upstream semconv relevant to Encore (`messaging.*`, `rpc.*`, Redis under `db.*`, `test.*`, `deployment.id`, `otel.sdk.*`, cloud resource attributes) is in development and still changes shape. We decided the **Encore semantic conventions** — a Weaver registry, codegenned into a Rust crate (`encore_semconv`) and, later, Go/TS/Py constants, and enforced by `weaver registry check` and `live-check` against captured OTLP — reference only *stable* upstream conventions, and use Encore's own domain vocabulary under `encore.*` (**declared names**: `encore.pubsub.topic`, `encore.bucket.name`, …, plus an **infra provider** dimension) for everything else. Encore emits under `encore.*` only data it must carry where upstream has no stable convention; some of it carries the same data as a development upstream attribute (`encore.pubsub.message.id`, `encore.test.name`, `encore.deploy.id`), and each moves to upstream once that stabilizes.

## Considered Options

- **Follow development upstream, pinned**: rejected — too risky; revisit if customers ask.
- **Mirror upstream names under `encore.*`**: rejected — development conventions change shape before stabilizing, so the prefix-strip migration it promises is illusory. Encore names follow Encore's domain instead, and move to upstream by explicit migration.

## Consequences

- Destinations show Encore's pub/sub, cache, bucket, and RPC spans as generic spans until upstream stabilizes and we adopt it.
- Structural parts stable in the OTel *spec* are always used: span kinds, links (pub/sub deliveries start a new trace linked to the publish span), status, W3C Trace Context. Encore writes no `tracestate` entry of its own; foreign entries pass through unchanged.
- Resource detectors stay off; destinations add cloud metadata.
- A signal Encore emits exactly as a stable upstream one defines it is imported (`imports:`), not re-declared: the HTTP server span is upstream `span.http.server`, the SQL database query span upstream `span.db.postgresql.client`. A refinement (`span_refinements:`) would add what Encore sets beyond it. Their opt-in development attributes are upstream's; Encore does not set them, and the policy checks only that the imported signal is stable. Codegen emits constants for their stable attributes. `live-check` (`--include-unreferenced`) resolves upstream attributes from the dependency whether imported or referenced, flagging development ones `not_stable`.
- Moving from `encore.*` to a newly stable upstream convention is a migration: for a transition period the value is emitted under both names, with the `encore.*` attribute marked `deprecated` (`renamed_to`) in the registry, then the `encore.*` name is removed.
