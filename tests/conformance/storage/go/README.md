# storage (Go)

The Go app of the [`storage`](../README.md) conformance spec: object storage,
Postgres and Redis through `sdk.encore.dev/v2/storage/objects`, `.../postgres`
and `.../redis`, held to the same [`check.expected`](../check.expected) as
[`../ts`](../ts), [`../py`](../py) and [`../rs`](../rs).

- `storage` is the one service, exposed on the gateway `api` at `/`. It is a
  plain `net/http` server, which declares the buckets `files` (versioned) and
  `public-files` (public), the database `storage` with its migrations, and the
  Redis database `cache`.
- An object's name may have slashes (`docs/a.txt`), so `/objects/{path...}`
  is served by one handler, which takes a last segment such as `exists` or
  `replace` as the action.

## Running

Build the SDK core first (`cargo xtask build-go-runtime` from the repository
root), then `encore run` here. `encore check < ../check.txt` runs the spec's
requests against a fresh instance.
