# runner

Runs each driver against every target and compares its transcript with
`../expected.txt`: one test per driver variant (`go`, `ts_bun`, `ts_node`,
`py`, `rs`). It needs Go, and each driver's toolchain, so it runs only when
`ENCORE_GRPC_CONFORMANCE` is set:

```sh
ENCORE_GRPC_CONFORMANCE=1 cargo test -p encore-grpc-conformance
ENCORE_GRPC_CONFORMANCE=1 cargo test -p encore-grpc-conformance --test conformance ts_bun
```

A driver is `../<lang>/run`, run with `bun` or `node` as its argument for
`ts`, in its own directory, once per target, with a timeout of 120s (15
minutes for the first target, whose run builds the driver). The variants of
one driver run one at a time, since they share its directory. The stderr of
a run that fails, or whose transcript differs, is printed with the test's
output.

The generated clients the drivers call are checked in by
`cargo test -p encore-clientgen --test conformance_fixture`
(`ENCORE_UPDATE_FIXTURES=1` to rewrite them), for the service `conformance`
with the `api` entry `grpc`:

| Driver | Where | What |
|---|---|---|
| `go` | `go/encore_gen/clients/conformancegrpc` | package `conformancegrpc` |
| `ts` | `ts/encore_gen/clients` | `index.ts` exports the namespace `conformance`; the client is `conformance/grpc.ts` |
| `py` | `py/encore_gen` | `encore_gen.clients.conformance.grpc`, with `py/` on the path |
| `rs` | `rs/src/encore_gen` | `mod encore_gen;` in the crate root; `encore_gen::clients::conformance::grpc` |

Don't set `UPDATE_EXPECT`: it would write a driver's transcript to
`expected.txt`, which is the suite's spec.
