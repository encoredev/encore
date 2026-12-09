#!/usr/bin/env bash
# Called from a checkout of main, Encore v2's upstream, with all origin
# branches and tags fetched.
set -euo pipefail

number='(0|[1-9][0-9]*)'
if [[ ! $RELEASE_VERSION =~ ^v($number\.$number)\.$number(-(alpha|beta)\.$number)?$ ]]; then
  echo "Expected a stable, alpha or beta release version such as v2.0.0 or v2.0.0-alpha.1" >&2
  exit 1
fi
branch="release/${BASH_REMATCH[1]}"
if git show-ref --verify --quiet "refs/tags/$RELEASE_VERSION"; then
  echo "$RELEASE_VERSION already exists. Supply its exact source_sha to retry it." >&2
  exit 1
fi

git config user.name 'github-actions[bot]'
git config user.email '41898282+github-actions[bot]@users.noreply.github.com'
if [[ $RELEASE_VERSION == *-* ]]; then
  base=${RELEASE_VERSION%-*}
  prerelease=${RELEASE_VERSION#*-}
  args=(--version "${base#v}" --channel "${prerelease%%.*}" --build-id "${prerelease#*.}")
else
  # A stable release is the base version alone.
  args=(--version "${RELEASE_VERSION#v}" --channel stable)
fi
if git show-ref --verify --quiet "refs/remotes/origin/$branch"; then
  git switch -c "$branch" "origin/$branch"
  git merge --no-edit origin/main
else
  git switch --no-track -c "$branch" origin/main
fi
cargo xtask prepare-release "${args[@]}"
