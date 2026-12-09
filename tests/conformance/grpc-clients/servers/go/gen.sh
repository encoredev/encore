#!/usr/bin/env bash
# Generates the Go code for the suite's protos into gen/, with the protoc
# plugins at the versions go.mod's tool directives pin. The protos have no
# go_package, since they are not only Go's, so the import path is given here.
# Run from anywhere; the output is checked in.
set -euo pipefail

cd "$(dirname "$0")"
pkg=encore.dev/tests/conformance/grpcclients/servers/gen/conformance/v1
bin=$(mktemp -d)
trap 'rm -rf "$bin"' EXIT
GOBIN=$bin go install tool

m=""
for f in conformance/v1/conformance.proto conformance/v1/presence.proto; do
  m="$m,M$f=$pkg;conformancev1"
done
m=${m#,}

rm -rf gen
mkdir gen
PATH=$bin:$PATH protoc -I ../../proto \
  --go_out=gen --go_opt=paths=source_relative,"$m" \
  --go-grpc_out=gen --go-grpc_opt=paths=source_relative,"$m" \
  --connect-go_out=gen --connect-go_opt=paths=source_relative,"$m" \
  conformance/v1/conformance.proto conformance/v1/presence.proto
