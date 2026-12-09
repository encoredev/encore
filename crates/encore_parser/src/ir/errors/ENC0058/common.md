# Duplicate domain name

Two `encore.domain.json` files declare the same `name` within the same parent domain (or both at the top level of the application).

## Why this happens

Encore identifies each domain by its slash-separated path from outermost to innermost — for example, `billing/payments` is the `payments` domain nested inside `billing`. Two sibling domains with the same name produce identical paths, making `within(...)` policy checks and app metadata ambiguous.

## How to fix

1. Inspect both `encore.domain.json` paths reported in the diagnostic.
2. Rename one of the sibling domains (or merge them under a single parent directory if they represent the same domain).

Domains under *different* parent domains may freely share a name — for example, `billing/reports` and `identity/reports` have distinct paths and do not conflict.

## Related

- [ENC0057: Invalid domain definition](https://encore.dev/docs/errors/ENC0057) — valid `encore.domain.json` fields and placement rules
- [ENC0060: Invalid policy](https://encore.dev/docs/errors/ENC0060) — referencing domain paths with `within('billing/payments', ...)`
