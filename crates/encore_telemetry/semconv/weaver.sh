#!/usr/bin/env bash
# Checks the Encore semantic convention registry and generates code from it.
#
# Usage: crates/encore_telemetry/semconv/weaver.sh check|generate|verify
set -euo pipefail

WEAVER_VERSION=0.26.1
here="$(cd "$(dirname "$0")" && pwd)"
rust_out="$here/../src"

if ! command -v weaver >/dev/null || [[ "$(weaver --version)" != "weaver $WEAVER_VERSION" ]]; then
  echo "weaver $WEAVER_VERSION required: https://github.com/open-telemetry/weaver/releases/tag/v$WEAVER_VERSION" >&2
  exit 1
fi

cloud="$here/model/cloud"
args=(-p "$here/policies" --v2)

case "${1:-}" in
  check|generate|verify) ;;
  *) echo "usage: $0 check|generate|verify" >&2; exit 2 ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/model" "$tmp/model/local"
cp "$cloud/"*.yaml "$tmp/model/"
cp "$here/model/local/"*.yaml "$tmp/model/local/"

generate() {
  local out="$1"
  weaver registry generate -r "$tmp/model" "${args[@]}" -t "$here/templates" --quiet rust "$out"
  rustfmt --edition 2021 "$out/semconv.rs"
}

case "$1" in
  check)
    weaver registry check -r "$cloud" "${args[@]}"
    weaver registry check -r "$tmp/model" "${args[@]}"
    ;;
  generate) generate "$rust_out" ;;
  verify)
    generate "$tmp"
    diff -u "$rust_out/semconv.rs" "$tmp/semconv.rs" || { echo "generated code is stale; run crates/encore_telemetry/semconv/weaver.sh generate" >&2; exit 1; }
    ;;
esac
