# docs

The Encore documentation is no longer authored in this repo. It's published at
https://encore.dev/docs.

The one exception is `<lang>/runtime/` (`go`, `py`, `rs` and `ts`), which is
left here: these are the Cloud SDKs' API references, generated from each SDK's
source so that generation stays next to it. The docs site fetches them from
this repo when it builds.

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
