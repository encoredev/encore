# Vendored: rrweb

The page recorder and the replayer of [rrweb](https://github.com/rrweb-io/rrweb)
(MIT, see `LICENSE-rrweb`), as published to npm and unchanged but for the
last line, the source map comment, which is removed:

| File | From |
|---|---|
| `rrweb-record.min.js` | `@rrweb/record@2.2.2`, `dist/record.umd.min.cjs` |
| `rrweb-replay.min.js` | `@rrweb/replay@2.2.2`, `dist/replay.umd.min.cjs` |
| `rrweb-replay.min.css` | `@rrweb/replay@2.2.2`, `dist/style.min.css` |

The recorder is what a browser Encore runs for a system test is given to
record its pages with. The replayer is in each recording Encore writes, a
single HTML file, to play it back.

To update, take the same files from a later version:

```sh
npm pack @rrweb/record@<version> @rrweb/replay@<version>
```

The record and replay versions must be the same: the replayer reads the
events of the recorder of its own version.
