## TypeScript

```ts
import { Gauge } from "@encore.dev/sdk/metrics";
import { Field } from "@encore.dev/sdk/reqctx";
import { secret } from "@encore.dev/sdk/config";

// ❌ metric starts with a digit; Request Context field uses `_`; secret uses `-`
const activeUsers = new Gauge("1h_active_users");
const tenantId = new Field<string>("tenant_id");
const stripeKey = secret("stripe-api-key");

// ✅ valid names for each resource kind
export const activeUsers = new Gauge("active_users_1h");
export const tenantId = new Field<string>("tenant-id");
export const stripeKey = secret("StripeAPIKey");
```
