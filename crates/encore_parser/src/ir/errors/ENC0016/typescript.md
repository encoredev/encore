## TypeScript

Component names use hyphens (`-`), not underscores (`_`), and must match an existing manifest's `"name"`:

```ts
import { serviceClient } from "@encore.dev/sdk/clients";
import { frontend } from "@encore.dev/sdk/env";

// ❌ underscores do not match "user-billing" / "web-app"
const badSvc = serviceClient("user_billing");
const badWeb = frontend("web_app");

// ✅ exact manifest names
const billing = serviceClient("user-billing");
const web = frontend("web-app");
```
