## TypeScript

```ts
import { Subscription } from "@encore.dev/sdk/pubsub";

// ❌ in a service with "api": false, nothing would consume it
const _ = new Subscription(orders, "fulfil", { handler });

// ✅ consumed by the service's "fulfillment" Worker
const _ = new Subscription(orders, "fulfil", {
  handler,
  worker: "fulfillment",
});
```
