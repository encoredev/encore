## TypeScript

```ts
// lib/flags.ts — outside any service directory
import { config } from "@encore.dev/sdk/config";

interface Flags {
  enableNewCheckout: boolean;
}

// ❌ service-scoped config outside a service
const badFlags = config<Flags>("flags");

// ✅ shared config (values live in flags.config.toml beside encore.app.json)
export const flags = config<Flags>("flags", { scope: "shared" });
```

Use `{ scope: "global" }` instead for a config that every service can read without recording per-service dependencies.
