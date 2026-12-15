#!/usr/bin/env bash
# Exercise nightly preparation without changing the checkout's tags.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
release="$root/.github/scripts/release.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
git init -q
git -c user.name=test -c user.email=test@example.com commit --allow-empty -qm initial
export GITHUB_OUTPUT="$tmp/output" GITHUB_ENV="$tmp/env" NIGHTLY_BUILD_ID=20261215

git tag v1.99.0
git tag v3.0.0-beta.1
git tag v2.12.0-nightly.20261214
if bash "$release" nightly 2>error; then exit 1; fi
grep -q 'No stable Encore' error

git tag v2.9.9
git tag v2.10.3
bash "$release" nightly
grep -Fxq 'should_build=true' output
grep -Fxq 'version=v2.11.0-nightly.20261215' output

# Later jobs must use the prepared version, even if a new tag has appeared.
git tag v2.11.0
export RELEASE_CHANNEL=nightly RELEASE_VERSION=v2.11.0-nightly.20261215
export RELEASE_SHA
RELEASE_SHA=$(git rev-parse HEAD)
BUILD_ID=20261215 bash "$release" prepare-build
grep -Fxq 'EXPECTED_VERSION=2.11.0-nightly.20261215' env
if BUILD_ID=20261216 bash "$release" prepare-build 2>error; then exit 1; fi
grep -q 'Release version mismatch' error

git tag nightly
: > output
bash "$release" nightly
[[ $(cat output) == should_build=false ]]
