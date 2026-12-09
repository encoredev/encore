# storage (Python)

The Python app of the [`storage`](../README.md) conformance spec: one FastAPI
service, `storage`, exposed on the gateway `api` (`gateway/`), with the
buckets `files` (versioned) and `public-files` (public), the database
`storage` and the Redis database `cache`.

- Object names hold slashes, so its routes take them as `{name:path}`, and
  the routes with a suffix (`/exists`, `/replace`, ...) come before the bare
  `/objects/{name:path}`.
- The signed and public URLs are fetched with httpx, from `encore-dev[httpx]`.

## Running

Build the Python runtime first (`cargo xtask build-py-runtime` from the
repository root), then `encore run` here. `encore check < ../check.txt` runs
the spec's requests against a fresh instance.
