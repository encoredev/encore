# Reserved variable name in `.env` file

An `.env` or `.env.local` file defines an environment variable starting with `ENCORE_`.

## Why this happens

`ENC0062` is a **warning** because Encore reserves the `ENCORE_` prefix for runtime environment variables it injects into every service process (such as `ENCORE_LISTEN_ADDR` and `ENCORE_GATEWAY_URL_<NAME>`).

- Locally under `encore run`, Encore overwrites reserved `ENCORE_*` variables with its own runtime values.
- In deployed environments, reserved variables from `.env` are stripped from metadata and rejected by the service runtime.

As a result, services never observe the value written in `.env`. (`PORT` and `ENCORE_LISTEN_ADDR` are also ignored for services without emitting a warning because standalone tools frequently set them in `.env` files, and commands run via `encore exec` are not service processes so they still see variables from `.env`.)

## How to fix

1. Rename the application variable so it does not start with `ENCORE_` (for example, `APP_API_URL` instead of `ENCORE_API_URL`).
2. If you were trying to override a built-in Encore runtime variable (such as a gateway URL or listen address), use Encore's built-in mechanisms instead: read `ENCORE_LISTEN_ADDR` as supplied by Encore, look up gateway/frontend URLs via the SDK (`env.gateway("api").url`), or pass `--gateway-url` to `encore build dist` for self-hosted static frontends.

## Related

- [ENC0048: Invalid `.env` file syntax](https://encore.dev/docs/errors/ENC0048) — `.env` quoting and escaping rules
- [ENC0049: Undefined variable in `.env` file](https://encore.dev/docs/errors/ENC0049) — `$NAME` expansion scope in `.env` files
- [ENC0063: Unknown secret referenced in `.env` file](https://encore.dev/docs/errors/ENC0063) — injecting Encore secrets with `${secret:NAME}`
