# Unknown secret referenced in `.env` file

An `.env` or `.env.local` file references `${secret:NAME}`, but at least one service receiving that variable has no access to a secret named `NAME`.

## Why this happens

Secret values are never committed inside `.env` files. Instead, Encore supports `${secret:NAME}` placeholders in `.env` / `.env.local` and substitutes the real secret value from Encore's secret store when starting each service process.

A service can resolve `${secret:NAME}` only if `NAME` is declared in code as:

- A **service-scoped secret** declared inside that service, **or**
- A **shared** or **global** secret declared anywhere in the app (referencing a shared secret in a service's `.env` automatically grants that service access to it).

A frequent trigger is putting `API_KEY=${secret:StripeKey}` in the **app-root `.env`** file: root `.env` variables apply to *every* service in the app (unless overridden), so if `StripeKey` is only declared as a service-scoped secret in `billing`, every *other* service fails validation with `ENC0063`.

## How to fix

1. **Secret is only for one service**: move the variable out of the app-root `.env` and into that service's own `.env` (beside its `encore.service.json`), and make sure the secret is declared in that service's code.
2. **Secret is shared across multiple services**: declare the secret once with `shared` scope (`secret("StripeKey", { scope: "shared" })` / `secrets.New[string]("StripeKey", secrets.Config{Scope: secrets.Shared})` / `Secret[str]("StripeKey", scope="shared")` / `Secret::new("StripeKey").shared()`).
3. **Secret was never declared in code**: declare it in code first (secrets must exist in code before Encore can provision or inject them), then set its local value with `encore secret set <Name>`.

## Workarounds

- **Third-party library that reads credentials only from `process.env` / `os.Getenv` / `os.environ`**: declare the secret in your service code using the Encore SDK, keep the `${secret:NAME}` mapping in that service's `.env` file (so Encore injects it into the process environment at startup), and set the secret value via `encore secret set <service>.<Name>` rather than committing credentials to `.env`.

## Related

- [ENC0031: Secret declared outside a service](https://encore.dev/docs/errors/ENC0031) — service vs. shared vs. global secret scopes
- [ENC0048: Invalid `.env` file syntax](https://encore.dev/docs/errors/ENC0048) — syntax rules for `.env` files
- [ENC0049: Undefined variable in `.env` file](https://encore.dev/docs/errors/ENC0049) — `$NAME` vs `${secret:NAME}`
