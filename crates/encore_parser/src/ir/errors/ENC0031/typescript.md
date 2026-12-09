## TypeScript

```ts
// lib/stripe.ts — outside any service directory
import { secret } from "@encore.dev/sdk/config";

// ❌ service-scoped secret cannot be declared outside a service
const stripeKey = secret("StripeKey");

// ✅ declare as a shared secret if multiple services share one value
export const stripeKey = secret("StripeKey", {
  scope: "shared",
  description: "Stripe API key shared by billing and webhooks",
});
```

Use `{ scope: "global" }` if every service in the app should receive the secret without tracking per-service reads.
