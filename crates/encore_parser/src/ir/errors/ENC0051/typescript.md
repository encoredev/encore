## TypeScript

```ts
import { Subscription } from "@encore.dev/sdk/pubsub";

// ❌ filter must be a string literal
const region = "eu";
const _ = new Subscription(orders, "eu-fulfilment", {
  handler,
  filter: `attrs.region == "${region}"`,
});

// ❌ filters are CEL: combine tests with `&&`, `||` and `!`, not `and`, `or` and `not`
const _ = new Subscription(orders, "eu-fulfilment", {
  handler,
  filter: `attrs.region == "eu" and not (attrs.kind startsWith "test-")`,
});

// ✅
const _ = new Subscription(orders, "eu-fulfilment", {
  handler,
  filter: `attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")`,
});
```
