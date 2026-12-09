## TypeScript

Pass an imported topic or a `Topic.named` binding — never a bare string or an unresolved variable:

```ts
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";

// ✅ bind to a topic declared in another service (or import it from ./topics)
const orders = Topic.named<OrderEvent>("orders");

export const processOrders = new Subscription(orders, "process-orders", {
  handler: async (msg) => {
    // handle msg.data
  },
});
```
