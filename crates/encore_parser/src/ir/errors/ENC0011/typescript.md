## TypeScript

The `migrations` path is resolved relative to the file calling `new Database(...)`:

```ts
// orders/src/db.ts
import { Database } from "@encore.dev/sdk/storage/postgres";

// ❌ climbs out of orders/src/
const bad = new Database("orders", { migrations: "../migrations" });

// ✅ migrations live under orders/src/migrations/
export const db = new Database("orders", { migrations: "./migrations" });

// ✅ Drizzle ("drizzle" or "drizzle/v1") or Prisma ("prisma") migrations
export const drizzleDb = new Database("orders", {
  migrations: { path: "./drizzle", source: "drizzle" },
});
```

If your migrations live at `orders/migrations/`, declare `new Database("orders", { migrations: "./migrations" })` in `orders/db.ts` and import it from `orders/src/`.
