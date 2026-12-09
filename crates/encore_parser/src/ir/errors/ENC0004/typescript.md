## TypeScript

Declare every resource at module scope and bind it to a single `const` variable:

```ts
import { secret } from "@encore.dev/sdk/config";
import { Counter } from "@encore.dev/sdk/metrics";

// ❌ declared inside a function — not discoverable
function loadKey() {
  const apiKey = secret("ApiKey");
  return apiKey();
}

// ❌ not bound to a variable
secret("ApiKey");

// ✅ declared at module scope, read inside functions
const apiKey = secret("ApiKey");
export function loadKey() {
  return apiKey();
}

// ✅ metric in shared code outside a service: opt into shared or global scope
export const requests = new Counter("requests_total", { scope: "shared" });
```
