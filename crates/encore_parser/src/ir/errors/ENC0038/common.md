# Invalid reference to a service, frontend, or gateway

A service base URL, service client, frontend URL, or gateway URL is looked up in a way Encore cannot resolve statically.

## Why this happens

Calling a service lookup (`serviceClient`/`NewServiceClient`/`service_client`/`ServiceClient::new` from the SDK's `clients` module, or `service`/`Service` from its `env` module) registers a **service-to-service dependency** in Encore's application graph (used for on-demand startup, service catalog, IAM, and policy checks), and looking up a frontend or gateway (`env`'s `frontend` and `gateway` functions) links the calling service to that public surface. To determine those dependencies at parse time, every lookup must follow three rules:

1. **String literal argument**: pass the target service, frontend, or gateway name directly as a string literal — not a variable, constant, template literal/f-string with interpolation, or unpacked argument.
2. **Direct call**: invoke the lookup function directly — do not store the function in a variable, pass it as a callback (like `.map(env.service)`), or access it dynamically via computed property lookup (`env[key]`).
3. **Inside a service (or system test suite)**: make the call inside a directory owned by a service (`encore.service.json`) or system test suite (`encore.systest.json`), so Encore knows which component owns the dependency.

## How to fix

1. Replace any variable, constant, or interpolated string with the literal component name (for example, `client("orders")`).
2. Call the SDK lookup function directly rather than aliasing or passing it as a function value.
3. If the lookup lives in shared library code outside any service, pass the resolved client or base URL string in from the calling service as a parameter.

## Workarounds

- **Selecting between a known set of services dynamically at runtime**: write a small helper function *inside the calling service* that switches/matches over the runtime key and calls the SDK lookup with a string literal in each branch. Encore then statically discovers all possible target dependencies while keeping runtime dispatch dynamic.
- **Calling an external URL outside your Encore app**: do not use `encore/services` — use a regular HTTP client with a URL from a typed [Config](https://encore.dev/docs/errors/ENC0040) resource.

## Related

- [ENC0016: Unknown dependency](https://encore.dev/docs/errors/ENC0016) — literal component name does not match any declared service, frontend, or gateway
- [ENC0035: Infrastructure resource used outside a service](https://encore.dev/docs/errors/ENC0035) — the same ownership rule for infrastructure resources in shared libraries
