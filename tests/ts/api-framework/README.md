# TypeScript API Framework fixture

Two services declaring their endpoints with `@encore.dev/framework` (parser ADR
0010). `users` has an `index.ts` with middleware; `orders` has none. Encore
generates each service's entry into `node_modules/.encore/<service>/entry.ts`.
Each service's `encore.service.json` routes the endpoints it exposes on the
gateway `api` in its `api.expose`: `expose: true` would name no gateway, and an
app has no default one.

```sh
bun install
encore check < check.txt
```

`check.txt` sends a body whose object has a member named `__proto__`, which
`tag` must take as a member, not the object's prototype; and has `remember`
set cookies whose values hold `+/=`, a date, and what a cookie can't hold as
it is, which `recall` must read back as they were set.

It ends with requests the framework refuses: an empty name, a body
that is no JSON or is over the endpoint's limit (400), and `GET /users/99`
(404).
