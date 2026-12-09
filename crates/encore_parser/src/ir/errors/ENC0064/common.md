# Invalid system test suite definition

An `encore.systest.json` file could not be parsed as valid JSON/schema or is placed in an invalid directory.

## Why this happens

An `encore.systest.json` file marks a directory as a **system test suite** — end-to-end tests executed by `encore test` against your whole application (multiple services, real Pub/Sub delivery, databases, and gateways) rather than isolated unit tests inside one service.

Every key in `encore.systest.json` is optional (so `{}` is valid), and unknown keys are rejected strictly because omitting a key like `clients` or `gateways` defaults to "all of them" — a typo would silently change which clients are generated.

Common causes:

- **Invalid `name`**: must follow DNS-label rules (1–63 characters, lowercase letters, digits, hyphens, starting with a letter, not ending with `-`, no `--`). When omitted, Encore normalizes the directory name (e.g., `system_tests` -> `system-tests`); directories whose normalized name is invalid (such as starting with a digit like `01-e2e`) must set `"name"` explicitly.
- **Ambiguous or missing `lang`**: `"typescript"`, `"go"`, `"python"`, or `"rust"`. When omitted, Encore infers `lang` from the nearest project file (`package.json`, `go.mod`, `pyproject.toml`, `Cargo.toml`) in the suite directory or an ancestor directory within the app. Set `"lang"` explicitly if no project file exists or multiple languages share the directory.
- **Invalid `test`, `clients`, `gateways`, `start`, or `data` fields**:
  - `data` must be `"per-test"` (default: isolated databases, Redis, and buckets per test) or `"shared"` (shared state across tests, useful when testing background Worker loops or polling jobs).
  - `clients` / `gateways` / `start` cannot contain empty or duplicate names.
- **Nested inside or wrapping a service**: system test suites must live in a sibling directory beside your services, never inside a service directory or wrapping one ([ENC0020](https://encore.dev/docs/errors/ENC0020)).

## How to fix

Place `encore.systest.json` in its own sibling directory and check every key against the supported schema:

```json
{
  "name": "checkout",
  "lang": "typescript",
  "test": { "type": "script", "script": "test" },
  "clients": ["orders", "billing"],
  "gateways": ["api"],
  "start": ["orders"],
  "data": "per-test"
}
```

Use `"clients": []` or `"gateways": []` if the suite does not need generated clients.

## Related

- [ENC0065: Duplicate system test suite name](https://encore.dev/docs/errors/ENC0065) — suite colliding with another suite or a service name
- [ENC0066: Infrastructure resource declared in a system test suite](https://encore.dev/docs/errors/ENC0066) — binding service resources with `named` in system tests
- [ENC0020: Overlapping roots](https://encore.dev/docs/errors/ENC0020) — directory placement rules for suites and services
- [ENC0016: Unknown dependency](https://encore.dev/docs/errors/ENC0016) — listing an unknown service in `clients` or `start`
- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — listing an unknown gateway in `gateways`
