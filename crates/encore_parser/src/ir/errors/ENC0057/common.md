# Invalid domain definition

An `encore.domain.json` file could not be parsed as valid JSON/schema or is placed inside a service directory.

## Why this happens

An `encore.domain.json` file groups the services, frontends, gateways, and resources beneath its directory into a named architectural **domain** (used for service catalog organization, inherited tags, and CEL policies).

Common causes:

- **Invalid or missing `name`**: required; must follow DNS-label rules (1–63 characters, lowercase letters, digits, and hyphens, starting with a letter, not ending with `-`, no `--`).
- **Unknown keys or invalid JSON**: `encore.domain.json` is strict JSON; only `name`, `description`, `tags`, and `policies` (plus `$schema`) are accepted.
- **Placed inside a service's subdirectory**: domains can wrap services, nest inside parent domains, or sit in the *same* directory alongside a single `encore.service.json` — but a domain cannot be placed in a subdirectory beneath a service because every file under a service belongs to that service.

## How to fix

1. Place `encore.domain.json` in a directory at or above the services it groups (never in a subdirectory inside a service).
2. Ensure the file is valid strict JSON with a valid `name` and no unknown keys:

```json
{
  "name": "billing",
  "description": "Invoices, payments, and the ledger.",
  "tags": { "data": "pci", "tier": "core" }
}
```

## Related

- [ENC0058: Duplicate domain name](https://encore.dev/docs/errors/ENC0058) — two sibling domains sharing a name
- [ENC0059: Invalid tags](https://encore.dev/docs/errors/ENC0059) — naming and count limits for `tags`
- [ENC0060: Invalid policy](https://encore.dev/docs/errors/ENC0060) — writing CEL `policies` inside `encore.domain.json`
- [ENC0020: Overlapping roots](https://encore.dev/docs/errors/ENC0020) — directory ownership rules for services, frontends, and gateways
