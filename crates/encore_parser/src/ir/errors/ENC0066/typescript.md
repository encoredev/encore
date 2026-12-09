## TypeScript

Bind to existing service resources with `.named(...)` instead of calling `new`:

```ts
// systemtests/checkout.test.ts
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Topic } from "@encore.dev/sdk/pubsub";

// ❌ declares new infrastructure inside the system test suite
const badDb = new Database("billing");

// ✅ binds to resources declared by your app's services
const billingDb = Database.named("billing");
const orders = Topic.named<OrderEvent>("orders");
```
