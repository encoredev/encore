#!/bin/sh
# Build the Redis the integration tests compare against into ./redis_src.
#
# TLS needs the OpenSSL headers. If the compiler doesn't find them, set
# OPENSSL_PREFIX to a directory with OpenSSL's include/ and lib/.

set -eu

VERSION=8.12.0
# From https://github.com/redis/redis-hashes
SHA256=b0100a879b2d45dc97d8fda941127609d648f8913008db1b65a2f72a8ae36c8b

cd "$(dirname "$0")"
rm -rf ./redis_src/
mkdir -p ./redis_src/
cd ./redis_src/
curl -fsSL "https://download.redis.io/releases/redis-${VERSION}.tar.gz" -o ./redis.tar.gz
if command -v sha256sum >/dev/null; then
	sum=$(sha256sum ./redis.tar.gz)
else
	sum=$(shasum -a 256 ./redis.tar.gz)
fi
if [ "${sum%% *}" != "$SHA256" ]; then
	echo "redis-${VERSION}.tar.gz: checksum mismatch" >&2
	exit 1
fi
tar -xf ./redis.tar.gz
(cd "./redis-${VERSION}/src/" && make BUILD_TLS=yes)
cp "./redis-${VERSION}/src/redis-server" .
cp "./redis-${VERSION}/src/redis-cli" .
# The source has Go files of its own, which go mod tidy would pick up.
rm -rf "./redis-${VERSION}/" ./redis.tar.gz
