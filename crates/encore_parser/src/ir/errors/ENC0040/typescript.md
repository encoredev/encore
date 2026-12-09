## TypeScript

Config types must be interfaces or type aliases defined in your app, composed of objects, strings, numbers, booleans, arrays, `Record<string, T>`, literal unions, `T | null`, and discriminated unions of object types tagged with a common literal field (such as `kind: "card"`). Classes, `Date`, `bigint`, `any`, tuples, functions, undiscriminated unions, and opaque external or built-in types (such as `Map` or `URL`) are not supported.

Express validation constraints with intersections of the SDK's marker types, and use `Duration` (written as strings like `"30s"` in config files):

```ts
import {
  config,
  type Duration,
  type Int,
  type Min,
  type Max,
} from "@encore.dev/sdk/config";

// ❌ unsupported types: Date, Map, nullable root
interface BadCheckout {
  launchAt: Date;
  limits: Map<string, number>;
}

// ✅ supported schema with validation markers and Duration
interface Checkout {
  launchAt: string; // parse ISO-8601 string in code
  limits: Record<string, number & Int & Min<1>>;
  maxItems: number & Int & Min<1> & Max<500>;
  paymentTimeout: Duration;
}

export const checkout = config<Checkout>("checkout");
```
