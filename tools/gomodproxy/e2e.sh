#!/usr/bin/env bash
# Publishes the Go SDK's modules into a module proxy in a temp directory, and
# builds and runs a program using them there with a plain `go build`: no
# go.work, no installed SDK, a module cache of its own. Its other
# dependencies come from proxy.golang.org.
#
# Needs `cargo xtask build-go-runtime` run first, which stages
# the header and the host's archives. Prints the sizes downloaded and the
# build times. Leaves the directory, whose path it prints, for a look.
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
version="${VERSION:-v2.0.0-e2e.1}"
work="$(mktemp -d)"
echo "e2e: in $work"

(cd "$repo/tools/gomodproxy" && GOWORK=off go run . -repo "$repo" -version "$version" -out "$work/proxy")

export GOWORK=off CGO_ENABLED=1 GOFLAGS=-modcacherw
export GOPROXY="file://$work/proxy,https://proxy.golang.org"
export GONOSUMDB=sdk.encore.dev,framework.encore.dev
export GOMODCACHE="$work/modcache" GOCACHE="$work/gocache"

mkdir "$work/app"
cd "$work/app"
cat >go.mod <<EOF
module example.com/app

go $(sed -n 's/^go //p' "$repo/sdk/go/go.mod")

require sdk.encore.dev/v2 $version
EOF
cat >main.go <<'EOF'
// A program that reads a secret through the Encore SDK core.
package main

import (
	"fmt"

	"sdk.encore.dev/v2/secrets"
)

var greeting = secrets.New[string]("Greeting", secrets.Config{Scope: secrets.Global})

func main() {
	fmt.Println("secret from the core:", greeting.Value())
}
EOF

time go mod tidy
echo "e2e: downloaded $(du -sh "$GOMODCACHE/cache/download" | cut -f1), of which the Encore modules $(du -sh "$GOMODCACHE/cache/download/sdk.encore.dev" | cut -f1)"
echo "e2e: cold build"
time go build -o app .
echo "e2e: rebuild after a change"
echo '// changed' >>main.go
time go build -o app .
echo "e2e: gateway variant"
time go build -tags encore_gateway -o app-gateway .

config='{"environment":{"app_id":"a","app_slug":"a","env_id":"e","env_name":"local","env_type":"development","cloud":"local"},'
config+='"infra":{"resources":{"app_secrets":[{"rid":"g","encore_name":"Greeting","data":{"source":{"embedded":"aGVsbG8gZnJvbSB0aGUgbW9kdWxl"}},"services":["*"]}]}},'
config+='"deployment":{"deploy_id":"d","hosted_services":[{"name":"svc"}]}}'
out="$(ENCORE_RUNTIME_CONFIG="$config" ENCORE_SERVICE=svc ./app 2>/dev/null)"
echo "e2e: $out"
[ "$out" = "secret from the core: hello from the module" ]
echo "e2e: ok"
