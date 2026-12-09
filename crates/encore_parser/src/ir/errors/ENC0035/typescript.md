## TypeScript

Accept a permissioned handle in shared library code, and construct it inside the calling service:

```ts
// lib/storage.ts — outside any service
import type { Uploader } from "@encore.dev/sdk/storage/objects";

// ❌ calling uploads.upload(...) directly here has no owning service
// ✅ accept a permissioned reference as a parameter
export async function saveReport(bucket: Uploader, data: Buffer) {
  await bucket.upload("report.pdf", data);
}
```

```ts
// billing/reports.ts — inside the "billing" service
import { Bucket, type Uploader } from "@encore.dev/sdk/storage/objects";
import { saveReport } from "../lib/storage";

const reports = new Bucket("reports");

export async function generate(data: Buffer) {
  // ✅ permission is attributed to the "billing" service
  await saveReport(reports.ref<Uploader>(), data);
}
```
