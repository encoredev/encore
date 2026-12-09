## TypeScript

```ts
import { CronJob } from "@encore.dev/sdk/cron";

// ❌ 90s is not a multiple of 60s; 45m does not evenly divide 24 hours
const bad1 = new CronJob("welcome-email", {
  path: "/internal/welcome-email",
  every: "90s",
});
const bad2 = new CronJob("sync", {
  path: "/internal/sync",
  every: "45m",
});

// ✅ fixed interval that evenly divides 24 hours
export const welcomeEmail = new CronJob("welcome-email", {
  path: "/internal/welcome-email",
  every: "10m",
});

// ✅ or a 5-field cron expression (daily at 04:00 UTC)
export const nightly = new CronJob("nightly", {
  path: "/internal/nightly",
  schedule: "0 4 * * *",
});
```
