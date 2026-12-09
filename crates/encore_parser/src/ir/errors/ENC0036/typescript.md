## TypeScript

Ensure a primary declaration with the exact same name, resource kind, and (for Request Context fields) JSON shape exists in the app:

```ts
// users/db.ts — primary declaration (once in the app)
import { Database } from "@encore.dev/sdk/storage/postgres";
export const db = new Database("users", { migrations: "./migrations" });
```

```ts
// billing/users.ts — bind by matching name and kind
import { Database } from "@encore.dev/sdk/storage/postgres";

// ❌ typo: no Postgres database named "user" exists
const bad = Database.named("user");

// ✅ matches the Postgres database declared in users/db.ts
const usersDb = Database.named("users");
```
