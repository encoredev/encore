# storage (TypeScript)

The TypeScript app for the [`storage`](..) spec: object storage, Postgres and
Redis beyond plain reads and writes, the counterpart of the `go/`, `py/` and
`rs/` apps.

`storage` is an Express service, run with Bun, exposed on the gateway `api`
(`gateway/`) at `/`. It holds:

- the buckets `files` (`versioned`) and `public-files` (`public`): `upload`
  with `notExists`, `uploadIfMatch` and `removeIfMatch` with the revision
  `attrs` read, `list`, signed and public URLs fetched with `fetch`, and a
  download of a kept version;
- the database `storage`, with transactions (`begin`, `commit`, `rollback`),
  a read handle (`read()`), and a unique violation told by its
  `DatabaseError` code;
- the Redis database `cache`: strings, expiry, the data types, and a
  transaction.

An object's name may hold slashes, so its routes take the rest of the path
(`/objects/*name`).

## Running

Install the dependencies (`bun install`), then `encore run` here.
`encore check < ../check.txt` runs the spec's requests against a fresh
instance.
