# Static frontends are built to files of their own

An `encore.frontend.json` frontend is static files (parser ADR 0002). `encore
build dist` and `encore build oci` build static frontends when given
`--frontends-out <DIR>`, each into `<DIR>/<name>/`, and record each in
`build_info` (its name, output directory, digest, and serving-rules path).
`--frontends <names>` selects a subset; `dist` writes them to
`<output>/frontends/` by default. A deployer serves the files where it likes
(e.g. a CDN or object store); the container edge never serves them
(`encore_gateway` ADR 0008).

## Build and environment

- A frontend is built with its configured `build` command (by default its
  `build` package script) on the build host, after installing its packages as a
  TypeScript service does (ADR 0002). A frontend that fails to build fails the
  build.
- In a build for an environment, Encore sets the URL of each gateway the
  frontend lists in `gateways` as environment variables
  (`ENCORE_GATEWAY_URL_<NAME>` and bundler-prefixed variants, parser ADR 0018)
  from `--gateway-url-template` and `--gateway-url`, under any `--build-env`
  file values (ADR 0010). Because gateway URLs are baked into static assets, a
  static frontend's files are per environment.

## Filtering and serving rules

- What is delivered from `build.output` (`dist` by default) excludes every
  dotfile and dot-directory except `/.well-known/**`, and then applies the
  frontend's `build.exclude` globs (`/`-rooted, `*` within a segment, `**`
  across segments, leading `!` re-including, later entries winning). The build
  reports how many files were excluded, and fails if no files remain or if the
  configured `not_found` file is absent.
- The frontend's **serving rules** — `not_found`, `trailing_slash`,
  `redirects`, `rewrites`, `headers`, `content_security_policy`, `files` — are
  written beside its output directory as `<DIR>/<name>.serving.json`,
  referenced by `build_info`'s `serving` field. The JSON holds `gateways`
  (those the frontend lists, referenced by rewrites and `encore://gateways`)
  and the parser IR's `Serving` rules (`encore_parser::ir::Serving`), omitting
  defaults other than `trailing_slash`; an omitted `not_found` means the
  deployer derives the default from the files (`404.html` with 404 if present,
  else `index.html` with 200). Writing it beside rather than inside the output
  directory keeps it from being served as a static asset, and keeping it out of
  `build_info` keeps `build_info` focused on build outputs.

## Considered options

- **In the metadata directory, like migrations**: rejected. A frontend is a
  potentially large build deliverable, not metadata a deployer inspects before
  building; requiring it in `--metadata-out` would force building every
  frontend.
- **A command of its own**: rejected. Building frontends in the same `encore
  build` invocation shares package installs and concurrency.
- **In a container image, served by the edge**: deferred. Serving static files
  well (SPA fallbacks, caching, compression, edge distribution) is what a CDN
  already does.
