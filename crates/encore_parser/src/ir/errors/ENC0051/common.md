# Invalid subscription filter

A Pub/Sub subscription `filter` is not a string literal, has invalid CEL syntax, or violates Google Cloud Pub/Sub or Amazon SNS filter constraints.

## Why this happens

Subscription filters run inside the cloud Pub/Sub broker (AWS SNS or GCP Pub/Sub) to drop unwanted messages before they reach your service. Encore must compile every filter statically at parse time into a portable subset of [CEL](https://cel.dev) supported by both cloud providers.

Supported CEL operations (over message attributes `attrs`):

- Equality and inequality: `attrs.region == "eu"`, `attrs.region != "eu"`
- Set membership: `attrs.region in ["eu", "us"]`, `!(attrs.region in ["eu", "us"])`
- Prefix match: `attrs.region.startsWith("eu-")` (`endsWith` and `contains` are not supported)
- Presence check: `has(attrs.region)`, `!has(attrs.region)` (or `"iana.org-lang" in attrs` for attribute keys containing `-` or `.`)
- Boolean logic: `&&`, `||`, `!`, and parentheses

> **Legacy syntax**: filters previously used expr-style keywords (`and`, `or`, `not`, `startsWith`). If a filter still uses that syntax, the error message shows the exact CEL equivalent to write instead.

> **Missing attributes**: a missing attribute reads as the empty string — positive checks (`attrs.kind == "order"`) do not match missing attributes, while negated checks (`attrs.kind != "test"`) **do** match messages with no `kind` attribute.

Cloud provider limits enforced at parse time:

- **Attribute names**: letters, digits, `_`, `-`, `.` only; cannot start with `AWS.`, `Amazon.`, `goog`, `encore_`, or `encore-`. Use bracket notation `attrs["iana.org-lang"]` when a key contains `-` or `.`.
- **Attribute values**: non-empty, and cannot contain `"`, `\`, or control characters.
- **Single condition per attribute in `&&` clauses**: Amazon SNS forbids testing the same attribute twice in a conjunction (such as `attrs.k.startsWith("a") && attrs.k != "ab"`). Combining a presence check with one value check (`has(attrs.k) && attrs.k != "v"`) is allowed.
- **GCP size limit**: compiled GCP filter expression must be at most **256 bytes**.
- **Amazon SNS complexity limit**: at most **5 attributes** and **150 value combinations** (each list entry counts as 1, negated checks count as 2, and counts across `&&` clauses multiply).

## How to fix

1. Write the filter as a compile-time string literal (never interpolated with variables).
2. Use CEL operators (`&&`, `||`, `!`, `.startsWith(...)`, `in [...]`, `has(...)`) and bracket notation for keys with hyphens or dots.
3. Simplify overly complex filters so they stay within SNS's 5-attribute / 150-combination limit and GCP's 256-byte limit, and avoid testing the same attribute twice inside an `&&` clause.

## Workarounds

- **Unsupported operations (`endsWith`, `contains`, regexes, numeric ranges, payload field filtering) or exceeding SNS/GCP limits**:
  - **Pre-compute a routing attribute when publishing**: instead of filtering on complex combinations or suffixes, compute a clean categorical attribute at publish time (for example, `bucket: "eu-prod"` or `is_retryable: "true"`) and filter on `attrs.bucket == "eu-prod"`.
  - **Coarse broker filter + in-handler check**: use a simple broker filter for the broadest partition (such as `attrs.region == "eu"`), then inspect the remaining attributes or `msg.data` at the top of your subscription handler and return early (`nil` / `Ok(())`) for messages you want to ignore.
  - **Separate topics**: if distinct event categories need many independent filter rules, split them into dedicated topics.

## Related

- [ENC0008: Invalid field value](https://encore.dev/docs/errors/ENC0008) — other Pub/Sub subscription option limits (`maxAttempts`, `maxConcurrency`)
- [ENC0032: Subscription on an unknown topic](https://encore.dev/docs/errors/ENC0032) — binding subscriptions to declared topics
- [ENC0052: Subscription references an unknown worker](https://encore.dev/docs/errors/ENC0052) — routing a subscription to a service Worker
- [ENC0060: Invalid policy](https://encore.dev/docs/errors/ENC0060) — CEL expressions used in architectural policies
