# storage (Rust)

The Rust app of the [`storage`](..) conformance spec: object storage,
Postgres and Redis beyond the reads and writes [`basics`](../../basics)
covers, the Rust counterpart of `../go`, `../ts` and `../py`.

- `storage` is the app's one service, an axum server on the gateway `api`
  (`gateway/`), with a versioned bucket, `files`, a public one,
  `public-files`, a database, `storage`, and a Redis database, `cache`.
  Each endpoint is in [`../README.md`](../README.md). Signed and public URLs
  are fetched with the SDK's own reqwest (`encore::clients::reqwest`).

The fixture is a Cargo workspace of its own, as the app is copied out of the
repository to be run.

## Running

`encore run` here, or `encore check < ../check.txt` to run the spec's requests
against a fresh instance.
