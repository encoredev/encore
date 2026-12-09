# 0003 — Declarative app and service manifests (`encore.app.json`, `encore.service.json`)

The parser has one uniform model and no v1 compatibility or edition mode:

- **The app manifest is `encore.app.json`**, matching `encore.service.json`,
  `encore.gateway.json`, `encore.frontend.json`, `encore.domain.json`, and
  `encore.systest.json`. All manifests are read as HuJSON (supporting comments
  and trailing commas). A directory holding a legacy `encore.app` file is not
  an Encore v2 app root; root discovery stops with an error telling the user
  to rename or migrate it.
- **Every service is explicitly declared by an `encore.service.json` file** in
  its directory root (services may not nest, `ENC0020`). Every source file in
  a service's directory subtree belongs to that service.
- **Infrastructure is declared through the v2 Infra SDKs** (`sdk.encore.dev/v2`,
  `@encore.dev/sdk`, `encore` in Python, `encore-dev` in Rust). Legacy
  `encore.dev/*` re-exports declare nothing.
- **APIs are declared explicitly**: via `api.specs` (`openapi`, `graphql`,
  `grpc`, `http`), or by opting a Go or TypeScript service into Encore's v2
  API framework (`"type": "encore-api"`, ADRs 0010 and 0023).

## Consequences

- `encore.app.json` is descriptive: editing it re-parses metadata without
  restarting running services.
- There is no edition flag or legacy synthesized-service code path anywhere
  in the parser, daemon, or code generators.
- The parser's `go list` uses the standard Go toolchain with the local v2
  modules rather than a patched Go toolchain.
