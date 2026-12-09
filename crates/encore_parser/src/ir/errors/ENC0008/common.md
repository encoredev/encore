# Invalid field value

A resource configuration field was given a literal value outside the range or allowed set Encore accepts.

## Why this happens

Even when a configuration option is written as a compile-time literal of the right syntactic shape, Encore validates its value against SDK and cloud provider constraints at parse time.

Common causes:

- **Pub/Sub subscriptions**:
  - `maxAttempts` / `MaxAttempts` / `max_attempts` must be an integer between `1` and `100` (counting the initial delivery; `maxRetries` / `max_retries` has been replaced by `maxAttempts` / `max_attempts`, where `maxRetries: 4` becomes `maxAttempts: 5`).
  - `maxConcurrency` / `MaxConcurrency` / `max_concurrency` must be an integer between `1` and `2147483647`.
  - `worker` / `Worker` must be a string literal.
- **Pub/Sub topics**: `deliveryGuarantee` in TypeScript must be `"at-least-once"` or `"exactly-once"`; `ExactlyOnce` / `exactly_once` in Go and Python must be a boolean literal.
- **Object storage buckets**: `storageClass` / `storage_class` must be `"standard"`, `"infrequent"`, `"cold"`, or `"auto"`, and `public` / `versioned` / `objectRetention` must be boolean literals.
- **Redis**: `persistent` / `Persistent` must be a boolean literal.
- **Histogram metrics**: explicit bucket boundaries must be finite, strictly increasing numbers.
- **Resource tags**: tag maps must be literal key-value mappings of string literals (see also [ENC0059](https://encore.dev/docs/errors/ENC0059)).

## How to fix

1. Replace the invalid value with one of the accepted choices or ranges named in the error message.
2. If you migrated from `maxRetries` / `max_retries`, switch to `maxAttempts` / `max_attempts` and add `1` to keep the same total delivery count.
3. Ensure boolean and numeric options are written as literals (not variables or strings).

## Workarounds

- **Retry counts above 100 or custom backoff**: if a subscription needs longer retry durability than `maxAttempts: 100`, let messages dead-letter and replay them (locally with `encore pubsub release <topic> <sub>`), or store retry state in Postgres and schedule retries from a cron job or worker.
- **Note on GCP Pub/Sub**: GCP enforces a minimum of 5 delivery attempts before dead-lettering, so setting `maxAttempts` below 5 still retries up to 5 times on GCP.

## Related

- [ENC0002: Invalid resource configuration](https://encore.dev/docs/errors/ENC0002) — non-literal or malformed config objects
- [ENC0056: Invalid bucket lifecycle or retention config](https://encore.dev/docs/errors/ENC0056) — cloud limits on bucket lifecycle and retention days
- [ENC0059: Invalid tags](https://encore.dev/docs/errors/ENC0059) — character and count limits on tag keys and values
- [ENC0051: Invalid subscription filter](https://encore.dev/docs/errors/ENC0051) — Pub/Sub CEL filter syntax and cloud limits
