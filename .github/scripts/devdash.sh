#!/usr/bin/env bash
# The dev dashboard build the CLI embeds, published by the webapp repo under
# gs://encore-releases2/devdash/<webapp commit>/devdash.tar.gz, with
# devdash/latest naming the newest. Requires gcloud with read access there.
#
#   devdash.sh fetch   download the pinned build into target/devdash/ and print
#                      its path, for ENCORE_DEVDASH_TARBALL
#   devdash.sh bump [<webapp commit>]
#                      pin a build (default: latest) with its sha256
#
# The pin, crates/encore_devdash/devdash.pin, is `<webapp commit> <sha256>`,
# or `latest` to embed the newest build.
set -euo pipefail

DEST=gs://encore-releases2/devdash
ROOT=$(git rev-parse --show-toplevel)
PIN="$ROOT/crates/encore_devdash/devdash.pin"

fail() {
  echo "Error: $*" >&2
  exit 1
}

# Strip a CR so a native Windows gcloud's output compares as expected.
latest() {
  gcloud storage cat "$DEST/latest" | tr -d '\r\n'
}

# Downloads the build of $1 to $2, unless it is already there.
download() {
  [[ "$1" =~ ^[0-9a-f]{40}$ ]] || fail "not a webapp commit: $1"
  [[ -f "$2" ]] && return
  mkdir -p "$(dirname "$2")"
  gcloud storage cp "$DEST/$1/devdash.tar.gz" "$2.tmp" >&2
  mv "$2.tmp" "$2"
}

sha256() {
  sha256sum "$1" | cut -d' ' -f1
}

case "${1:-}" in
  fetch)
    # `read` fails at end of file, even after a line with no trailing newline.
    read -r commit hash < "$PIN" || [[ -n "${commit:-}" ]] || fail "empty pin: $PIN"
    [[ "$commit" == latest ]] && commit=$(latest)
    tarball="$ROOT/target/devdash/$commit.tar.gz"
    download "$commit" "$tarball"
    # gcloud verifies the transfer; the pin's hash checks it is the build pinned.
    if [[ -n "${hash:-}" && "$(sha256 "$tarball")" != "$hash" ]]; then
      rm -f "$tarball"
      fail "devdash $commit does not match the sha256 in $PIN"
    fi
    # A path cargo can read on Windows too.
    if command -v cygpath > /dev/null; then cygpath -m "$tarball"; else echo "$tarball"; fi
    ;;
  bump)
    commit=${2:-$(latest)}
    tarball="$ROOT/target/devdash/$commit.tar.gz"
    download "$commit" "$tarball"
    echo "$commit $(sha256 "$tarball")" > "$PIN"
    echo "Pinned devdash $commit" >&2
    ;;
  *) fail "usage: devdash.sh {fetch|bump [<webapp commit>]}" ;;
esac
