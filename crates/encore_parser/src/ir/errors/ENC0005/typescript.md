## TypeScript

### Separate resources: use distinct names

```ts
import { Topic } from "@encore.dev/sdk/pubsub";

export const orders = new Topic<OrderEvent>("orders");

// ❌ "orders" is already declared above
const moreOrders = new Topic<OrderEvent>("orders");

// ✅ give the second topic its own name
export const shipments = new Topic<ShipmentEvent>("shipments");
```

### Same resource in another service: bind by name

Use `Bucket.named`, `Database.named` (Postgres, ClickHouse, Redis), `Topic.named<Msg>`, `OrderedTopic.named<Msg>`, or `Field.named<T>` instead of calling `new` a second time:

```ts
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Field } from "@encore.dev/sdk/reqctx";

// ✅ bind to resources declared by another service (in any language)
const ordersDb = Database.named("orders");
const currentUser = Field.named<User>("user");
```
