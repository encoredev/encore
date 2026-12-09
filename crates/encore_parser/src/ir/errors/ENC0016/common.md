# Unknown dependency

A service, system test suite, or SDK URL lookup references a service, frontend, or gateway that does not exist in the application (or a service lists itself or a duplicate in `clients`).

## Why this happens

Encore builds a static service dependency graph to wire service discovery, generate typed clients, start dependencies on demand in `encore run` / `encore test`, and evaluate architectural policies. Every declared or code-level component reference must resolve to a real component in the app:

- **Generated clients (`clients` in `encore.service.json` or `encore.systest.json`, and `start` in `encore.systest.json`)**: every entry must match the `"name"` of another service's `encore.service.json`. A service cannot list itself or list the same service twice.
- **Service lookups in code**: calling `serviceClient("users")` / `service("users")` (TypeScript), `clients.NewServiceClient("users")` / `env.Service("users")` (Go), `clients.service_client("users")` / `env.service("users")` (Python), or `ServiceClient::new("users")` / `encore::env::service("users")` (Rust) registers a dependency on `"users"`, so a service with that name must exist.
- **Frontend and gateway URL lookups in code**: looking up a frontend or gateway URL requires a matching `encore.frontend.json`, `encore.gateway.json`, or service-hosted `frontend` / `gateway` section.
- **Exact name matching**: names are matched verbatim without normalizing `-` and `_` — looking up `"web_app"` will not match a frontend named `"web-app"`.

## How to fix

1. Compare the referenced name against the available component names printed in the error message and fix any typo or separator mismatch (`-` vs `_`).
2. If the target component has not been created yet, add its `encore.service.json`, `encore.frontend.json`, or `encore.gateway.json` manifest (or a `frontend` / `gateway` section on a service).
3. Remove self-references or duplicate entries from `clients`.

## Workarounds

- **Calling an external third-party HTTP API**: do not use `encore/services` clients for external URLs — those are only for services within your Encore app. Use your language's normal HTTP client (`fetch`, `net/http`, `httpx`, `reqwest`) and store the base URL in a typed [Config](https://encore.dev/docs/errors/ENC0040) resource.

## Related

- [ENC0038: Invalid reference to a service, frontend, or gateway](https://encore.dev/docs/errors/ENC0038) — non-literal or indirect URL lookup calls
- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — unknown gateway named in `api.expose`, `gateways`, or `encore.systest.json`
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — DNS-label naming rules (hyphens, not underscores)
