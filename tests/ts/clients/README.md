# Generated TypeScript clients

The service-to-service clients Encore generates for a TypeScript service that
lists `catalog` in its `clients`, checked in under `encore_gen/` as the daemon
lays them out: catalog's `api` has an OpenAPI entry, a GraphQL one named
`storefront`, and a gRPC one, whose messages `protoc-gen-es` generates in
`encore_gen/protos/`. `cargo test -p encore-clientgen --test ts_fixture`
keeps them what the generators write (`ENCORE_UPDATE_FIXTURES=1` rewrites
them), with the plugin `cargo xtask stage-components` stages.

The project depends only on `@encore.dev/sdk` and, for the gRPC client, its
peer dependencies. With the SDK's dist and runtime built
(`cargo xtask build-ts-runtime`):

```sh
bun install
npm run typecheck   # tsc under nodenext and bundler resolution, every strict flag
npm test            # calls.test.ts under Bun, against a mock of catalog
npm run test:node   # the same, compiled, under Node
```
