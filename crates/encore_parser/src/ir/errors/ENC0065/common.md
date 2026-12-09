# Duplicate system test suite name

Two `encore.systest.json` files resolve to the same suite `name`, or a system test suite has the same name as a service.

## Why this happens

`encore test --services <name>` selects both services and system test suites from one shared name space, so every service and every suite must have a distinct name.

A common surprise is omitting `"name"` in two suites located in identically named subdirectories (for example, `billing/e2e/encore.systest.json` and `orders/e2e/encore.systest.json`): because a suite without `"name"` derives its name from its directory basename (`"e2e"`), the two suites collide.

## How to fix

Set a distinct explicit `"name"` in `encore.systest.json` (for example, `"billing-e2e"` and `"orders-e2e"`), or rename the colliding service or suite directory:

```json
{
  "name": "billing-e2e"
}
```

## Related

- [ENC0064: Invalid system test suite definition](https://encore.dev/docs/errors/ENC0064) — how suite names are derived and validated
- [ENC0009: Duplicate service](https://encore.dev/docs/errors/ENC0009) — two services sharing a name
