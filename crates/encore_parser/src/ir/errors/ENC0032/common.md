# Subscription on an unknown topic

A Pub/Sub subscription references a topic that Encore cannot resolve to a declared topic in the application.

## Why this happens

Encore binds each subscription to the **topic resource** its first argument resolves to statically — not merely to a variable name. Left unchecked, a subscription pointing to an undeclared topic would deploy silently and never receive a single message.

Common causes:

- **Topic declared in another service or language**: trying to reference a topic without importing it or binding it with `Topic.named(...)` (`pubsub.Named` in Go).
- **Topic declaration failed to parse**: the topic itself had an earlier parse error (such as [ENC0001](https://encore.dev/docs/errors/ENC0001), [ENC0003](https://encore.dev/docs/errors/ENC0003), or [ENC0004](https://encore.dev/docs/errors/ENC0004)), so Encore never registered it.
- **Wrong argument or missing import**: passing a string literal topic name instead of a topic binding, passing a non-topic variable, or pointing at a topic that was renamed or deleted.

## How to fix

1. Check for earlier diagnostics on the topic's declaration file and fix them first.
2. Pass the topic's module/package-level binding (never a bare string name) as the first argument to the subscription constructor.
3. If the topic is declared in another service (or another language), bind to it by name at module scope using `named` (`Named` in Go), and pass that binding to the subscription constructor.

## Workarounds

- **Avoiding cross-service imports in a monorepo**: even when two services use the same language, you do not need to import one service's module from another. Declare the topic once in the publishing service and bind to it in the subscribing service using `Topic.named("...")` (`pubsub.Named` in Go, `Topic::named` in Rust, `Topic[T].named` in Python).

## Related

- [ENC0036: Reference to an unknown resource](https://encore.dev/docs/errors/ENC0036) — when a `Topic.named(...)` binding references a topic name that does not exist
- [ENC0005: Duplicate resource](https://encore.dev/docs/errors/ENC0005) — use `named` instead of declaring the topic twice
- [ENC0051: Invalid subscription filter](https://encore.dev/docs/errors/ENC0051) — CEL filter rules on subscriptions
- [ENC0052: Subscription references an unknown worker](https://encore.dev/docs/errors/ENC0052) — assigning a subscription to a service Worker
