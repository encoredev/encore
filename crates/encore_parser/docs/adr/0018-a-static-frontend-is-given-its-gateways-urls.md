# Gateway Clients depend on `@encore.dev/frontend`, and static frontends receive their gateways' URLs

## Gateway Client SDK coupling and explicit `baseURL`

Service-to-service generated clients are self-contained (plain fetch, embedded
`APIError`, injected via service discovery). **Gateway Clients** break that
convention: they import **`@encore.dev/frontend`** for the shared client
runtime (`APIError`, `ClientOptions`, `CallClient`, auth-hook invocation, SSE
parsing, and `graphql-transport-ws`), keeping generated files small and focused
on per-app types and methods.

A Gateway Client's URL is passed explicitly via the required `baseURL: string`
option in `ClientOptions` (there is no global `configure()` store, which would
introduce ES module import-order hazards and shared SSR state). Generated code
never reads environment variables directly; missing or empty `baseURL` values
throw at construction naming the gateway's environment variable. (System test
suite clients are the one exception: `baseURL` is optional and defaults to the
test session's gateway, ADR 0016.)

```ts
new Client({ baseURL: import.meta.env.VITE_ENCORE_GATEWAY_URL_API });
```

## Gateway URLs for static frontends

Encore supplies a static frontend (`encore.frontend.json`) with the URL of
each gateway in its `gateways` list as environment variables, both locally and
in per-environment builds:

- **Variable name:** `ENCORE_GATEWAY_URL_<NAME>`, uppercasing the gateway name
  with `-` replaced by `_` (`edge-api` → `ENCORE_GATEWAY_URL_EDGE_API`).
  Because gateway names are DNS labels without `_` (ADR 0017), names cannot
  collide.
- **Built-in bundler prefixes:** each variable is set bare and under the
  prefixes common bundlers expose to browser code: `VITE_`, `NEXT_PUBLIC_`,
  `PUBLIC_` (Astro, SvelteKit, Rsbuild), `NUXT_PUBLIC_`, and `VUE_APP_` (plus
  any custom `env_prefixes` declared in `encore.frontend.json`).
- **Which gateways:** those listed in the frontend's `gateways` field (which
  also determines which Gateway Clients are generated and which gateways allow
  the frontend's origins with credentials for CORS, ADR 0020).
- **Locally:** `encore run` and daemon sessions set these variables in the
  frontend dev server's environment (and its `dev.before` hook) to
  `http://<gateway>.localhost:<app-port>`. Changing `gateways` or
  `env_prefixes` marks a running frontend stale until restarted (workspace
  ADR 0001).
- **Deployed:** per-environment builds (`encore build --gateway-url-template`
  and `--gateway-url <gateway>=<url>`) inject the environment's gateway URLs
  into the static frontend build under any `--build-env` overrides (build ADRs
  0009, 0010).

A single function (`encore_parser::frontend::gateway_url_vars`) defines the
variable names for both run and build. Service-hosted frontends are Services
and read gateway URLs via the server SDK (`encore.env.gateway` and its
siblings) instead.

## Considered Options

- **Generated client reading `import.meta.env.*` / `process.env.*` directly**:
  rejected — couples generated code to bundler-specific static replacement
  chains and prevents apps from supplying custom URLs cleanly.
- **Module-global `configure()` store**: rejected — breaks top-level ES module
  client construction, leaks state across SSR requests, and trades a
  compile-time type error for a runtime failure.
- **Auto-detecting the frontend bundler to set only one prefix**: rejected —
  fragile in monorepos and meta-frameworks; setting the small fixed prefix set
  is harmless because bundlers only expose referenced variables.
- **Self-contained Gateway Clients without `@encore.dev/frontend`**: rejected —
  would duplicate streaming and protocol runtime code into every generated
  client.

## Consequences

- `@encore.dev/frontend` is a published runtime contract (`CallClient`,
  `ClientOptions`, `resolveBaseURL`); apps install `@encore.dev/frontend` (and
  Connect/protobuf packages when exposing gRPC).
- Static frontend build outputs are environment-specific because gateway URLs
  are baked in at build time.
