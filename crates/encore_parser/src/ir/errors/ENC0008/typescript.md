## TypeScript

```ts
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
import { Bucket } from "@encore.dev/sdk/storage/objects";

// ❌ "at-most-once" is not a valid deliveryGuarantee; maxAttempts must be 1–100
const badTopic = new Topic<SignupEvent>("signups", {
  deliveryGuarantee: "at-most-once" as any,
});
const badBucket = new Bucket("archive", { storageClass: "glacier" as any });

// ✅ valid values
export const signups = new Topic<SignupEvent>("signups", {
  deliveryGuarantee: "at-least-once", // or "exactly-once"
});
export const archive = new Bucket("archive", {
  storageClass: "cold", // "standard" | "infrequent" | "cold" | "auto"
});
export const welcome = new Subscription(signups, "welcome", {
  handler: handleSignup,
  retryPolicy: { maxAttempts: 10 }, // 1–100 (replaces maxRetries)
});
```
