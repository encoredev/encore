# config (Go)

The Go app of the [`config`](../README.md) conformance spec: a service's own
config and a shared one, through `sdk.encore.dev/v2/config`, held to the same
[`check.expected`](../check.expected) as [`../ts`](../ts), [`../py`](../py)
and [`../rs`](../rs).

- `configs` is the one service, exposed on the gateway `api` at `/`. It is
  a plain `net/http` server, which declares the config `settings`, with its
  files beside `encore.service.json`, the shared config `flags`, with its file
  beside `encore.app.json`, and the secret `ApiKey`, which `settings`'
  `api_key` reads.
- `motto` is optional as a pointer; `timeout` is a `config.Duration`; the
  change listener is registered with `OnChange` before the server starts.

## Running

Build the SDK core first (`cargo xtask build-go-runtime` from the repository
root), set the secret (`encore secret set configs.ApiKey`), then `encore run`
here. `encore check < ../check.txt` runs the spec's requests against a fresh
instance.
