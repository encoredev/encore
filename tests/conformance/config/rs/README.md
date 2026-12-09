# config (Rust)

The Rust app of the [`config`](..) conformance spec: a service's own config,
layered from its files for the environment, and a shared one, the Rust
counterpart of `../go`, `../ts` and `../py`.

- `configs` is the app's one service, an axum server on the gateway `api`
  (`gateway/`), with a secret, `ApiKey`, and a config of its own, `settings`,
  whose files are beside its `encore.service.json`. Its `api_key` field reads
  the secret.
- `flags.config.toml`, beside `encore.app.json`, is the value of `flags`, the
  shared config `configs` declares.

Each config, file and endpoint is in [`../README.md`](../README.md).

The fixture is a Cargo workspace of its own, as the app is copied out of the
repository to be run.

## Running

`encore secret set configs.ApiKey`, then `encore run` here, or `encore check <
../check.txt` to run the spec's requests against a fresh instance.
