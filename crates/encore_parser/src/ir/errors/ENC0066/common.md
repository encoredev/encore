# Infrastructure resource declared in a system test suite

An infrastructure resource (such as a database, bucket, topic, subscription, secret, config, or cron job) is declared in source code inside a system test suite (`encore.systest.json`).

## Why this happens

System test suites only execute during `encore test` and are never deployed, so they cannot own or provision cloud infrastructure of their own. Instead, system tests exercise the real services and resources declared by your application (accessing a service's resource from a system test does not grant IAM permissions to any service).

## How to fix

1. **Inspect or seed an existing service's database, bucket, cache, or topic**: bind to it by name using the SDK's `named` helper (`Named` in Go), which works across languages — or import the service's resource declaration directly when the suite uses the same language.
2. **Observe Pub/Sub messages in a system test**: do not declare a test-only `Subscription` inside the suite. Wait for asynchronous work to finish with `system.settled()` (`system.Settled(ctx)` in Go) and inspect the resulting side effects or use the SDK's system test telemetry helpers.

## Workarounds

- **Testing a subscription or event consumer that has no subscriber in production yet**: wait with `system.settled()` and verify state via the publishing service's API or database, or write a service-level unit test using `encoretest.Published` / `testing.published(topic)` which records published messages without needing a separate test-only subscription.

## Related

- [ENC0036: Reference to an unknown resource](https://encore.dev/docs/errors/ENC0036) — when a `named` binding does not match any declared service resource
- [ENC0064: Invalid system test suite definition](https://encore.dev/docs/errors/ENC0064) — configuring `encore.systest.json` (including `"data": "per-test"` vs `"shared"`)
- [ENC0019: Infrastructure resource declared in a frontend](https://encore.dev/docs/errors/ENC0019) — the same rule for standalone frontends
- [ENC0027: Infrastructure resource declared in a gateway](https://encore.dev/docs/errors/ENC0027) — the same rule for standalone gateways
