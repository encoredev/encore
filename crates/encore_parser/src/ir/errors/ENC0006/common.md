# Invalid resource name

A resource's name violates Encore's naming rules for that resource kind.

## Why this happens

Encore maps resource names directly to cloud infrastructure identifiers (RDS databases, S3/GCS buckets, SNS/GCP Pub/Sub topics, HTTP headers, environment/TOML keys, and OpenTelemetry metric instruments). Each resource kind enforces strict naming constraints at parse time so deployments never fail with provider-specific naming errors later.

Naming rules by resource kind:

- **Databases, buckets, subscriptions, cron jobs, caches**: 1–63 characters, starting with a lowercase letter (`a-z`), ending with a lowercase letter or digit (`a-z`, `0-9`), and containing only lowercase letters, digits, `-`, and `_` (for example, `user-files` or `orders_db`).
- **Databases (Postgres, ClickHouse, Redis)**: cannot start with `encore_` or `encore-` (reserved for Encore's internal databases).
- **Pub/Sub topics**: follow the general rule above and may also contain `.` (for example, `order.shipped`).
- **Request Context fields**: 1–63 characters, lowercase letters, digits, and `-` only — **no underscores (`_`)**, because fields travel in HTTP headers (such as `tenant-id`), and cannot start with `encore-`.
- **Secrets and Configs**: must be valid identifiers — starting with a letter (`A-Z`, `a-z`) or `_`, followed by letters, digits, and `_` (for example, `StripeAPIKey`, `checkout_settings`; hyphens and spaces are not allowed).
- **Metrics**: follow OpenTelemetry instrument naming rules — 1–255 characters, starting with a letter, followed by letters, digits, `_`, `.`, `-`, and `/`. Service-scoped metrics are exported as `<service>.<name>`, and the 255-character limit applies to the full exported name. Metric names cannot collide with Encore's built-in metrics (such as `http.server.request.duration`).

## How to fix

Rename the resource string literal to match the rule for its kind:

- Replace uppercase letters with lowercase for databases, buckets, topics, subscriptions, cron jobs, and Request Context fields.
- Replace `_` with `-` in Request Context field names, and replace `-` with `_` (or CamelCase) in secret and config names.
- Remove reserved `encore-` / `encore_` prefixes or leading digits.

## Related

- [ENC0005: Duplicate resource](https://encore.dev/docs/errors/ENC0005) — `-` and `_` are treated as equivalent for uniqueness
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — DNS-label naming rules for services and workers
- [ENC0059: Invalid tags](https://encore.dev/docs/errors/ENC0059) — naming rules for resource and component tags
