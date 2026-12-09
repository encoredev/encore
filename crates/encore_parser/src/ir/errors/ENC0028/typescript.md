## TypeScript

Remove `expose: true` from `api(...)` and route the endpoint through a named gateway in `encore.service.json`:

```ts
// users/users.ts
import { api } from "@encore.dev/framework";

// ❌ `expose: true` does not name a gateway
export const get = api(
  { expose: true, method: "GET", path: "/users/:id" },
  async (p: { id: string }): Promise<User> => { /* ... */ },
);

// ✅ omit `expose` in code and declare the gateway rule in encore.service.json
export const get = api(
  { method: "GET", path: "/users/:id" },
  async (p: { id: string }): Promise<User> => { /* ... */ },
);
```

Then expose the route on your named gateway in `users/encore.service.json`:

```json
{
  "name": "users",
  "lang": "typescript",
  "type": "encore-api",
  "api": {
    "expose": [{ "gateway": "api", "path": "/users/{id}" }]
  }
}
```
