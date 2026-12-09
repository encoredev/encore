# encore_devdash

The Encore dev dashboard server. Serves the dashboard's frontend on a plain
HTTP/axum listener. Also detects and launches the developer's editor
(`editors`), for the daemon's `Host.OpenEditor`.

## The frontend

The frontend is the webapp's `apps/devdash` build, embedded in the binary at
build time from the tarball `ENCORE_DEVDASH_TARBALL` names.

The webapp publishes a build for every change to its `main`
(`gs://encore-releases2/devdash/<webapp commit>/`). `devdash.pin` says which
one the CLI embeds: `<webapp commit> <sha256>`, or `latest` for the newest.
Release builds download it (`dist.yml`). With `gcloud` access to the bucket:

```bash
ENCORE_DEVDASH_TARBALL=$(bash .github/scripts/devdash.sh fetch) cargo build --bin encore
bash .github/scripts/devdash.sh bump   # pin the newest build
```

Or build one from a webapp checkout:

```bash
pnpm --filter @encoredev/devdash package   # writes apps/devdash/release/devdash.tar.gz
ENCORE_DEVDASH_TARBALL=$PWD/../webapp/apps/devdash/release/devdash.tar.gz cargo build --bin encore
```

Give an absolute path: the build script runs in the crate directory, so a
relative one resolves against `crates/encore_devdash`, not the repo root.

The daemon unpacks it into memory the first time the dashboard is opened. A
binary built without `ENCORE_DEVDASH_TARBALL` serves a page saying the
dashboard isn't included.

To work on the dashboard, run its `vite` dev server and set
`ENCORE_DEVDASH_URL` (e.g. `http://localhost:3001`) when starting the daemon:
the frontend is then reverse-proxied from there instead.

The frontend's data comes from the daemon's API, `encore.daemon.v3`
(`proto/encore/daemon/v3`, generated into `crates/encore_daemon_api`), which the
daemon serves on the same listener. See the daemon's ADR 0003,
`crates/encore_cli/src/daemon/workspace/docs/adr/0003-one-api-for-every-client.md`.

## TypeScript clients

The frontend's clients are generated from the shared proto tree and copied into
the dashboard frontend:

```bash
cd proto
buf generate            # writes proto/gen/ts/**
```

Then copy `proto/gen/ts/encore/daemon/v3/` into the dashboard frontend (under
`src/mod/api/proto/encore/daemon/v3/`).
