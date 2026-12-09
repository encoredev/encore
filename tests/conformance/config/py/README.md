# config (Python)

The Python app of the [`config`](../README.md) conformance spec: one FastAPI
service, `configs`, exposed on the gateway `api` (`gateway/`), with its own
config `settings`, the shared config `flags` and the secret `ApiKey`.

- A config's type is a dataclass: `timeout` is a `timedelta`, `max_items`
  is bounded with `Annotated[int, Min(1), Max(500)]`, and `motto`, a
  `str | None`, is `None` when no file sets it.
- `api_key` is a secret field, `Secret[str]`, whose default names the secret
  it reads; the secret is also declared at module scope, as usual.
- `settings.config.toml` and its overlays are beside
  `configs/encore.service.json`; `flags.config.toml`, a shared config's, is
  beside `encore.app.json`.
- `on_change` calls its listener on a thread of its own.

## Running

Build the Python runtime first (`cargo xtask build-py-runtime` from the
repository root), set the secret (`encore secret set configs.ApiKey`), then
`encore run` here. `encore check < ../check.txt` runs the spec's requests
against a fresh instance.
