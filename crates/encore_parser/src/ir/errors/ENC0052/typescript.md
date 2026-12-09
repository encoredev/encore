## TypeScript

```ts
import { Subscription } from "@encore.dev/sdk/pubsub";

// ❌ the orders service declares no Worker named "fulfilment"
const _ = new Subscription(orders, "fulfil", {
  handler,
  worker: "fulfilment",
});

// ✅
const _ = new Subscription(orders, "fulfil", {
  handler,
  worker: "fulfillment",
});
```
