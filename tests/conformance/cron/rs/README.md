# cron (Rust)

The Rust app of the [`cron`](..) conformance spec: cron jobs, the Rust
counterpart of `../go`, `../ts` and `../py`.

- `jobs` is the app's one service, an axum server on the gateway `api`
  (`gateway/`), with a database, `jobs`, and the cron jobs `record-run`,
  `nightly` and `failing`, each serving the path it is declared with. Each
  job and endpoint is in [`../README.md`](../README.md).

The fixture is a Cargo workspace of its own, as the app is copied out of the
repository to be run.

## Running

`encore run` here, then `encore cron trigger <job>` to run a job now.
`../../../smoke/tests/cron.rs` does both.
