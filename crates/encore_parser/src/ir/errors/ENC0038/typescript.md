## TypeScript

Call `service`, `gateway` or `frontend` from `@encore.dev/sdk/env` (and `serviceClient` from `@encore.dev/sdk/clients`) directly with a string literal inside a service:

```ts
import { serviceClient } from "@encore.dev/sdk/clients";
import { frontend, service } from "@encore.dev/sdk/env";

// ❌ variable or template literal with expressions
const target = "orders";
const bad1 = serviceClient(target);
const bad2 = service(`${target}`);

// ❌ storing the lookup function in a variable
const lookup = service;

// ✅ string literal passed directly
const orders = serviceClient("orders");
const ordersUrl = service("orders").url;
const web = frontend("web"); // the result is a value like any other
const webUrl = web.url;
```

Import aliases (`import { service as svc }`) and namespace imports (`import * as env from "@encore.dev/sdk/env"`) are allowed.

### Workaround: dynamic dispatch across known services

```ts
export function serviceClient(kind: "orders" | "billing") {
  switch (kind) {
    case "orders":
      return serviceClient("orders");
    case "billing":
      return serviceClient("billing");
  }
}
```
