## TypeScript

```ts
import { Bucket } from "@encore.dev/sdk/storage/objects";

// ❌ S3 requires >= 30 days before infrequent, and deletion must be after cold
const badLogs = new Bucket("logs", {
  lifecycle: [
    { moveToInfrequentAfterDays: 7, moveToColdAfterDays: 90, deleteAfterDays: 60 },
  ],
});

// ✅ valid transition spacing and deletion order
export const logs = new Bucket("logs", {
  lifecycle: [
    { moveToInfrequentAfterDays: 30, moveToColdAfterDays: 90, deleteAfterDays: 365 },
  ],
});

// ✅ short-lived temp files: delete directly without a storage-class transition
export const uploads = new Bucket("temp-uploads", {
  lifecycle: [{ prefix: "tmp/", deleteAfterDays: 7 }],
});
```
