# Encore's pingora-proxy

`pingora-proxy` 0.9.1 from crates.io (https://github.com/cloudflare/pingora,
`pingora-proxy` at f86ffda5d3ae), which every proxy of ours is built on, with
one change. Its Apache-2.0 license is kept in `LICENSE`. The root `Cargo.toml`
patches crates.io's `pingora-proxy` with it. Its examples, benchmarks and
development dependencies are left out.

## The change

An upgraded connection, a WebSocket's, ends when its own body does, and no
longer when the request's does (`proxy_handle_upstream` in `src/proxy_h1.rs`).
An upgrade request has no body, whose end is queued for the half that talks to
the service. When that half read the service's `101` before it took the end
from the queue, it took it for the end of the tunnel, and closed the connection
right after the `101`: https://github.com/cloudflare/pingora/issues/946. The
change is that of https://github.com/cloudflare/pingora/pull/1051.

Pingora's maintainers have landed a fix that is not in a release yet. **Drop
this copy** for the first release that has it: remove the directory, and its
lines in the root `Cargo.toml`. `an_upgrade_outlives_the_end_of_its_request` in
`encore_runtime_proxy` forces the order, so it fails if that release lacks it.

## Where it applies

To what is built from this repository: the CLI, the supervisor and the runtimes
released with them. Cargo applies no dependency's patches, so a Rust gateway
program, which builds `encore-gateway` from crates.io, has crates.io's
`pingora-proxy`.

It is not a workspace member, so the workspace's lints and formatting leave
the upstream code as it is.
