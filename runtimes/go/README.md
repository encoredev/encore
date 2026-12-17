# Encore v1 Go runtime

This module implements the [Encore v1 Go framework](https://encore.dev/docs/v1/go)
for apps with `encore.app`. For apps with `encore.app.json`, see the
[Cloud SDK for Go](https://encore.dev/docs/go) (`sdk.encore.dev/v2`).

The [public API generator](../../tools/publicapigen) generates the
[`encore.dev` API contract](https://github.com/encoredev/encore.dev) from this module.
It excludes the following implementation details.

- The [appruntime](./appruntime) packages, which are internal to Encore.
- Any internal packages, such as [pubsub/internal](./pubsub/internal), as those can't be accessed outside the Encore runtime.
- Any files with the suffix of `_internal.go` as those are implementation details and not expected to be called from outside an Encore application
- Any files with the suffix of `_test.go` as those simply form the testsuite for the runtime's implementation
- Any functions, types or variables which are not exported from the package (unless the comment `//publicapigen:keep` is present)
- The body of any functions, each body is replaced with a `panic()` call.
