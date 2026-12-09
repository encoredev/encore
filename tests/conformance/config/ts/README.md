# config (TypeScript)

The TypeScript app for the [`config`](..) spec: a service's own config and a
shared one, the counterpart of the `go/`, `py/` and `rs/` apps.

`configs` is an Express service, run with Bun, exposed on the gateway `api`
(`gateway/`) at `/`. It holds:

- `settings`, its own config (`config<Settings>("settings")`), from
  `configs/settings.config.toml` with the local environment's overlays on
  top: the `Int`, `Min` and `Max` constraints, a `Duration`, an optional
  field, and a `Secret<"ApiKey">` field that reads the service's secret
  `ApiKey`, declared with `secret()`. A listener given to `onChange` as the
  service starts keeps the greeting of the last value it was told of;
- `flags`, a shared config (`{ scope: "shared" }`), from `flags.config.toml`
  beside `encore.app.json`.

## Running

Install the dependencies (`bun install`), set the secret (`encore secret set
configs.ApiKey`), then `encore run` here. `encore check < ../check.txt` runs
the spec's requests against a fresh instance.
