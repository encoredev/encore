#!/usr/bin/env bash
# Release metadata for GitHub Actions. Requires cargo and jq.
set -euo pipefail

base_version() {
  # Avoid a CRLF terminator from native Windows jq in Bash command substitution.
  cargo metadata --locked --no-deps --format-version=1 |
    jq -ej '.packages[] | select(.name == "encore-cli") | .version'
}

fail() {
  local message="$*"
  if [[ "${GITHUB_ACTIONS:-}" == "true" ]]; then
    # Escape workflow-command data so input values cannot split the annotation.
    message=${message//%/%25}
    message=${message//$'\r'/%0D}
    message=${message//$'\n'/%0A}
    printf '::error::%s\n' "$message" >&2
  else
    printf 'Error: %s\n' "$message" >&2
  fi
  exit 1
}

verify_tag() {
  channel=$(cat crates/encore_cli/RELEASE_CHANNEL)
  cargo_version=$(base_version)
  if [[ "$channel" == "stable" ]]; then
    # A stable release is the Cargo version alone: no prerelease number.
    build_id=""
    expected_version="v$cargo_version"
  else
    build_id=${RELEASE_VERSION##*.}
    [[ "$channel" == "alpha" || "$channel" == "beta" ]] ||
      fail "Cannot tag $RELEASE_VERSION: crates/encore_cli/RELEASE_CHANNEL contains '$channel'; expected alpha, beta, or stable. Update and commit the release channel before tagging."
    [[ "$build_id" =~ ^(0|[1-9][0-9]*)$ ]] ||
      fail "Invalid prerelease number '$build_id' in '$RELEASE_VERSION'; expected a non-negative integer without leading zeros."
    expected_version="v$cargo_version-$channel.$build_id"
  fi
  [[ "$RELEASE_VERSION" == "$expected_version" ]] ||
    fail "Release version mismatch: requested '$RELEASE_VERSION', but Cargo version '$cargo_version', channel '$channel', and build ID '$build_id' require '$expected_version'. Update the release input or commit the intended source metadata."
}

prepare_nightly() {
  sha=$(git rev-parse HEAD)
  if git show-ref --verify --quiet refs/tags/nightly; then
    # Dereference annotated tags too. Checkout must fetch all tags/history.
    previous_sha=$(git rev-parse 'refs/tags/nightly^{commit}')
    if [[ "$previous_sha" == "$sha" ]]; then
      echo "Skipping nightly: $sha is already published."
      echo "should_build=false" >> "$GITHUB_OUTPUT"
      return
    fi
  fi

  # Stable tags live on release branches. Use the highest stable version
  # across all branches, ignoring v1, prereleases and previous nightlies.
  local tag base=
  while IFS= read -r tag; do
    if [[ "$tag" =~ ^v([2-9]|[1-9][0-9]+)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
      base="${BASH_REMATCH[1]}.$((BASH_REMATCH[2] + 1)).0"
      break
    fi
  done < <(git tag --list 'v*' --sort=-version:refname)
  [[ -n "$base" ]] || fail "No stable Encore v2 or later tag found. Fetch all release tags before preparing a nightly."
  # The nightly workflow supplies the UTC release date as YYYYMMDD.
  build_id=${NIGHTLY_BUILD_ID:?NIGHTLY_BUILD_ID is required}
  [[ "$build_id" =~ ^[0-9]{8}$ ]] || fail "Invalid NIGHTLY_BUILD_ID '$build_id'; expected a numeric UTC date (YYYYMMDD)."
  version="v$base-nightly.$build_id"
  {
    echo "should_build=true"
    echo "version=$version"
    echo "build_id=$build_id"
  } >> "$GITHUB_OUTPUT"
}

case "${1:-}" in
  nightly)
    prepare_nightly
    ;;
  tag)
    verify_tag
    {
      echo "version=$RELEASE_VERSION"
      echo "channel=$channel"
      echo "build_id=$build_id"
    } >> "$GITHUB_OUTPUT"
    ;;
  prepare-build)
    case "$RELEASE_CHANNEL" in
      dev|alpha|beta|nightly|stable) ;;
      *) fail "Invalid RELEASE_CHANNEL '$RELEASE_CHANNEL'; expected dev, alpha, beta, nightly, or stable." ;;
    esac
    if [[ "$RELEASE_CHANNEL" == "nightly" ]]; then
      # Distribution jobs have shallow checkouts. Reuse the version resolved
      # during preparation even if another stable tag has since been published.
      [[ "$RELEASE_VERSION" =~ ^v(([2-9]|[1-9][0-9]+)\.[1-9][0-9]*\.0)-nightly\.[0-9]{8}$ ]] ||
        fail "Invalid nightly version '$RELEASE_VERSION'."
      base=${BASH_REMATCH[1]}
    else
      base=$(base_version)
    fi
    if [[ "$RELEASE_CHANNEL" == "stable" ]]; then
      # A stable release is the base version alone: no prerelease number.
      [[ -z "${BUILD_ID:-}" ]] || fail "Invalid BUILD_ID '$BUILD_ID' for a stable release; a stable release has no prerelease number."
      version="$base"
    else
      [[ "$BUILD_ID" =~ ^[0-9]+(\.[0-9]+)*$ ]] || fail "Invalid BUILD_ID '$BUILD_ID'; expected numeric components separated by dots (for example 1 or 1.2)."
      version="$base-$RELEASE_CHANNEL.$BUILD_ID"
    fi
    [[ "v$version" == "$RELEASE_VERSION" ]] || fail "Release version mismatch: requested '$RELEASE_VERSION', but base version '$base', channel '$RELEASE_CHANNEL', and build ID '${BUILD_ID:-}' require 'v$version'."
    sha=$(git rev-parse HEAD)
    [[ "$sha" == "$RELEASE_SHA" ]] || fail "Source commit mismatch: checked out '$sha', but source_sha is '$RELEASE_SHA'. Pass the full commit SHA and ensure checkout uses that same commit."
    echo "EXPECTED_VERSION=$version" >> "$GITHUB_ENV"
    ;;
  *) fail "usage: release.sh {tag|nightly|prepare-build}" ;;
esac
