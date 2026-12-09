#!/usr/bin/env python3
"""Pins encore-v1 in components.toml to an Encore v1 release.

    python3 -I .github/scripts/pin-encore-v1.py            # the latest release
    python3 -I .github/scripts/pin-encore-v1.py v1.58.9
    python3 -I .github/scripts/pin-encore-v1.py --write    # into components.toml

Encore v1 is released by encoredev/releaser's release workflow, which uploads
each platform's archive to the encore-releases bucket (served at DOWNLOADS)
and then makes the GitHub release of encoredev/encore; the highest v1.x.y one
is the latest Encore v1. (Not GitHub's latest release: Encore v2 releases from
the same repository.) This downloads its archive for each platform Encore is
released for, hashing it as it arrives (nothing is kept or run), and prints the
[encore-v1] table with each archive's SHA-256 and size, or with --write puts it
in components.toml in place of the one there. A release of Encore runs this
before it builds the CLI (see .github/workflows/dist.yml), so that it pins the
latest Encore v1.

What is downloaded isn't trusted for being served: each archive must have the
SHA-256 the bucket stored for it when the release uploaded it, which DOWNLOADS
can't change. A release passes them in with --checksums: encoredev/releaser's
release-v2.yml reads them from S3's API (cmd/encore-v1-checksums) and dist.yml
hands them on. Without --checksums, they are read from GitHub instead, from
encoredev/homebrew-tap's formula, where the releaser publishes the same S3
checksums; it has no Windows archive, which is then pinned as downloaded, and
said so.

    python3 -I .github/scripts/pin-encore-v1.py --write \
        --checksums '{"version": "v1.58.9", "sha256": {"darwin-arm64": "…", …}}'

GH_TOKEN, when set, authenticates the GitHub API requests.
"""

import argparse
import hashlib
import itertools
import json
import os
import pathlib
import re
import sys
import urllib.parse
import urllib.request

RELEASES = "https://api.github.com/repos/encoredev/encore/releases?per_page=100&page={page}"
# The Homebrew formula's history, and the formula at one commit of it.
TAP_COMMITS = (
    "https://api.github.com/repos/encoredev/homebrew-tap/commits"
    "?path=Formula/encore.rb&per_page=100"
)
TAP_FORMULA = "https://raw.githubusercontent.com/encoredev/homebrew-tap/{sha}/Formula/encore.rb"
DOWNLOADS = "https://d2f391esomvqpi.cloudfront.net"

# Encore's platform names, and Encore v1's archives'.
PLATFORMS = {
    "darwin-arm64": "darwin_arm64",
    "darwin-amd64": "darwin_amd64",
    "linux-arm64": "linux_arm64",
    "linux-amd64": "linux_amd64",
    "windows-amd64": "windows_amd64",
}

# The platforms the Homebrew formula has no archive for, whose digests can't
# be checked.
UNPUBLISHED = {"windows_amd64"}

COMPONENTS_TOML = pathlib.Path(__file__).resolve().parents[2] / "components.toml"
HEADER = "[encore-v1]"


# The hosts this reads from, redirects included: GitHub's, and DOWNLOADS'.
HOSTS = {"api.github.com", "raw.githubusercontent.com", urllib.parse.urlsplit(DOWNLOADS).hostname}


def allowed(url):
    parts = urllib.parse.urlsplit(url)
    if parts.scheme != "https" or parts.hostname not in HOSTS:
        sys.exit(f"refusing to fetch {url}: only https from {sorted(HOSTS)}")
    return url


class Redirects(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return super().redirect_request(req, fp, code, msg, headers, allowed(newurl))


OPENER = urllib.request.build_opener(Redirects)


def fetch(url, headers=None):
    return OPENER.open(urllib.request.Request(allowed(url), headers=headers or {}))


def github(url):
    headers = {"Accept": "application/vnd.github+json"}
    token = os.environ.get("GH_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    with fetch(url, headers) as response:
        return response.read().decode()


def latest():
    """The highest v1.<minor>.<patch> tag among encoredev/encore's published
    releases, as encoredev/releaser's cmd/encore-v1-checksums finds it."""
    newest = None
    for page in itertools.count(1):
        releases = json.loads(github(RELEASES.format(page=page)))
        if not releases:
            break
        for release in releases:
            tag = release.get("tag_name", "")
            found = re.fullmatch(r"v1\.(\d+)\.(\d+)", tag)
            if release.get("draft") or release.get("prerelease") or not found:
                continue
            key = tuple(int(n) for n in found.groups())
            if newest is None or key > newest[0]:
                newest = (key, tag)
    if newest is None:
        sys.exit("encoredev/encore has no v1.<minor>.<patch> release")
    return newest[1]


def published(version):
    """The SHA-256 of each archive of `version`, by Encore v1's platform name,
    as the Homebrew formula of that release has them."""
    for commit in json.loads(github(TAP_COMMITS)):
        sha = commit.get("sha", "")
        if not re.fullmatch(r"[0-9a-f]{40}", sha):
            sys.exit(f"encoredev/homebrew-tap lists a commit that is no SHA: {sha!r}")
        formula = github(TAP_FORMULA.format(sha=sha))
        found = re.search(r'release_version\s*=\s*"([^"]+)"', formula)
        if found and found.group(1) == version:
            return dict(re.findall(r'"([a-z]+_[a-z0-9]+)"\s*=>\s*"([0-9a-f]{64})"', formula))
    sys.exit(f"encoredev/homebrew-tap has no formula for Encore v1 {version} to check it against")


def version_of(tag):
    version = tag.removeprefix("v")
    if not re.fullmatch(r"1\.\d+\.\d+", version):
        sys.exit(f"{tag!r} is no Encore v1 release (v1.<minor>.<patch>)")
    return version


def given(checksums, version):
    """The SHA-256 of each archive, by Encore v1's platform name, from the
    releaser's checksums of the release `version`: every platform's."""
    checksums = json.loads(checksums)
    if version_of(checksums.get("version", "")) != version:
        sys.exit(f"the checksums are for Encore v1 {checksums.get('version')!r}, not {version}")
    sha256 = checksums.get("sha256", {})
    expected = {}
    for ours, theirs in PLATFORMS.items():
        digest = sha256.get(ours, "")
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            sys.exit(f"the checksums have no SHA-256 for {ours}: {digest!r}")
        expected[theirs] = digest
    return expected


def table(version, expected, unchecked):
    lines = [
        HEADER,
        f'version = "{version}"',
        'description = "Encore v1, which runs the commands of Encore v1 apps '
        '(an encore.app and no encore.app.json)"',
        "",
        "[encore-v1.artifacts]",
    ]
    missing = [p for p in PLATFORMS.values() if p not in expected and p not in unchecked]
    if missing:
        sys.exit(f"there is no published digest of Encore v1 {version} for {missing}")
    for ours, theirs in PLATFORMS.items():
        url = f"{DOWNLOADS}/encore-{version}-{theirs}.tar.gz"
        print(f"downloading {url}", file=sys.stderr)
        digest = hashlib.sha256()
        size = 0
        with fetch(url) as response:
            for chunk in iter(lambda: response.read(1 << 20), b""):
                digest.update(chunk)
                size += len(chunk)
        if theirs in expected:
            if digest.hexdigest() != expected[theirs]:
                sys.exit(
                    f"{url} has SHA-256 {digest.hexdigest()}, but the release published "
                    f"{expected[theirs]}"
                )
        else:
            print(f"# {theirs}: no published digest to check against", file=sys.stderr)
        lines.append(
            f'{ours} = {{ sha256 = "{digest.hexdigest()}", size = {size}, url = "{url}" }}'
        )
    return "\n".join(lines) + "\n"


def write(text):
    current = COMPONENTS_TOML.read_text()
    # The table is the file's last: everything from its header on is it.
    at = current.find(f"\n{HEADER}\n")
    if at < 0:
        sys.exit(f"{COMPONENTS_TOML} has no {HEADER} table to replace")
    COMPONENTS_TOML.write_text(current[: at + 1] + text)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("version", nargs="?", help="v1.<minor>.<patch>, or latest (the default)")
    parser.add_argument("--write", action="store_true", help="replace the table in components.toml")
    parser.add_argument(
        "--checksums",
        help="the releaser's checksums of the release, as JSON, to check every archive against",
    )
    args = parser.parse_args()
    if args.version not in (None, "", "latest"):
        tag = args.version
    elif args.checksums:
        tag = json.loads(args.checksums).get("version", "")
    else:
        tag = latest()
    version = version_of(tag)
    if args.checksums:
        text = table(version, given(args.checksums, version), unchecked=set())
    else:
        text = table(version, published(version), unchecked=UNPUBLISHED)
    if args.write:
        write(text)
        print(f"pinned Encore v1 {version} in {COMPONENTS_TOML}", file=sys.stderr)
    else:
        print(text, end="")


if __name__ == "__main__":
    main()
