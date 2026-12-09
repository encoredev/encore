## TypeScript

Write `tags` as an inline object literal with lowercase keys and string-literal values:

```ts
import { Database } from "@encore.dev/sdk/storage/postgres";

// ❌ uppercase letters, reserved `encore` prefix, and runtime expression
const bad = new Database("payments", {
  migrations: "./migrations",
  tags: { Data: "PCI", encore_tier: "core", env: process.env.TIER ?? "dev" },
});

// ✅ lowercase literal keys and values
export const db = new Database("payments", {
  migrations: "./migrations",
  tags: { data: "pci", tier: "core" },
});
```
