# Invalid tags

A domain, service, frontend, gateway, endpoint, or infrastructure resource declares tags that violate Encore's tag naming, value, count, or literal rules.

## Why this happens

Tags are key/value metadata pairs (such as `{ "data": "pci", "tier": "core" }`) used both for architectural CEL policies and as cloud resource labels when Encore provisions infrastructure. To remain portable across AWS and Google Cloud, Encore enforces Google Cloud label rules statically at parse time:

- **Keys**: 1–63 characters, starting with a lowercase letter (`a-z`), containing only lowercase letters, digits, `_`, and `-`.
- **Values**: 0–63 characters (may be empty `""`), containing only lowercase letters, digits, `_`, and `-`.
- **Reserved prefix**: keys starting with `encore` (such as `encore-env` or `encore_team`) are reserved for Encore's own system labels.
- **Count limit**: at most **32 tags** per component or resource.
- **Static literals**: for resources declared in code, tag keys and values must be compile-time string literals (no environment variables, variables, or dynamic keys).

## How to fix

1. Lowercase all tag keys and values and replace disallowed characters (such as spaces, dots, slashes, or colons) with `-` or `_`.
2. Rename any key starting with `encore` (for example, `encore-owner` -> `owner`).
3. Replace runtime expressions (like `process.env.TIER`) with string literals.
4. Keep at most 32 tags on any single component or resource.

## Workarounds

- **Tagging every service and resource in a domain at once**: rather than repeating the same tags on dozens of resources, declare them once in an enclosing `encore.domain.json` — policies can inspect inherited tags via `effective_tags` (for example, `self.resource.effective_tags.data == 'pci'`).

## Related

- [ENC0060: Invalid policy](https://encore.dev/docs/errors/ENC0060) — matching `tags` and `effective_tags` in CEL policies
- [ENC0057: Invalid domain definition](https://encore.dev/docs/errors/ENC0057) — setting domain-level tags in `encore.domain.json`
- [ENC0008: Invalid field value](https://encore.dev/docs/errors/ENC0008) — non-literal tag map expressions in resource constructors
