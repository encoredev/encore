## TypeScript

Pass configuration options as an inline object literal with explicit `key: value` properties and literal values — no variables, spreads, or shorthand properties:

```ts
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";

export const signups = new Topic<SignupEvent>("signups");

const maxAttempts = 10;
async function handler(msg: { data: SignupEvent }) { /* ... */ }

// ❌ runtime variable and object shorthand `{ handler }` are not statically readable
const bad = new Subscription(signups, "send-welcome", {
  handler,
  retryPolicy: { maxAttempts },
});

// ✅ inline literal values and explicit `key: value` properties
export const sendWelcome = new Subscription(signups, "send-welcome", {
  handler: handler,
  retryPolicy: { maxAttempts: 10 },
});
```

Avoid spreading a shared config object or computing values at runtime:

```ts
import { Database } from "@encore.dev/sdk/storage/postgres";

const opts = { migrations: "./migrations" };

// ❌ spread object cannot be read statically
const db = new Database("orders", { ...opts });

// ✅ write the literal directly
export const db = new Database("orders", {
  migrations: "./migrations",
});
```
