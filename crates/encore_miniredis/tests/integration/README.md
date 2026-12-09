# Integration Tests

These tests compare encore-miniredis with a real Redis, byte for byte. They started as the integration tests of [miniredis](https://github.com/alicebob/miniredis) for Go, and `proto/` is its RESP client. Both are under its MIT license, in `../../MINIREDIS_LICENSE.txt`.

## How it works

Each test starts two servers, a real `redis-server` and `encore-miniredis-server`, both as subprocesses with the same config. It then runs identical commands against both and compares the raw RESP responses. Redis runs with `LC_ALL=C`, as in its official image, because the locale changes how Lua compares strings.

`encore-miniredis-server` reads its config from stdin, ignores `port`, and prints `PORT=<n>` to stdout when ready.

## Running

```bash
make test
```

This builds `encore-miniredis-server` (with TLS and Lua), builds the Redis to compare against into `./redis_src` the first time (see `get_redis.sh`, which pins the version), and runs the Go tests with `INT=1` set. Tests are skipped without `INT=1`.

Building Redis needs a C toolchain and the OpenSSL headers. If they aren't where the compiler looks, point `OPENSSL_PREFIX` at a directory with OpenSSL's `include/` and `lib/`. Redis links with `-flto` by default, which needs a linker that reads the compiler's LTO objects; `OPTIMIZATION=-O2` turns it off. Both are read from the environment:

```bash
OPENSSL_PREFIX=/opt/openssl OPTIMIZATION=-O2 make test
```

To compare against another Redis version, change `VERSION` and `SHA256` in `get_redis.sh` (hashes are in [redis-hashes](https://github.com/redis/redis-hashes)) and run `make clean test`.

## TLS certificates

`make test` generates them into `../../testdata/`. The server and client certificates are signed by a CA, because rustls's `WebPkiClientVerifier` rejects a self-signed `CA:TRUE` certificate used as an end-entity certificate.

- `ca.crt` / `ca.key`: self-signed CA, the trust root on both sides
- `server.crt` / `server.key`: server cert signed by the CA (`SAN: DNS:Server`)
- `client.crt` / `client.key`: client cert signed by the CA
