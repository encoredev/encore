# Encore documentation

The [Cloud SDK guides](https://encore.dev/docs) cover local development,
testing, and [deployment to AWS or Google Cloud](https://encore.dev/docs/guides/aws-gcp).
The [Markdown index](https://encore.dev/docs/llms.txt) links to individual
pages. Apps with an `encore.app` file and `encore.dev/...` imports use the
[Encore v1 docs](https://encore.dev/docs/v1).

This directory contains the generated Cloud SDK API references under
`<lang>/runtime/` (`go`, `py`, `rs`, and `ts`). The docs site fetches them
from this repo when it builds.

## Regenerating `<lang>/runtime/`

```sh
cargo xtask docs                # every SDK
cargo xtask docs --lang go,ts   # some of them
cargo xtask docs --check        # fail if the committed pages are stale, as CI does
```

The pages are generated, so change the doc comments in the SDK's source
(`sdk/<lang>`) rather than the pages. `xtask/src/docs.rs` describes what each
SDK's reference is generated with and the contract the pages follow.

## Feedback

Spotted something wrong or missing in the docs? Open an issue here on GitHub or
tell us on [Discord](https://encore.dev/discord) — we're glad to hear it.
