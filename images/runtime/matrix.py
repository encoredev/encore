#!/usr/bin/env python3
"""Resolves the runtime image matrix into a `docker buildx bake` file.

For each (Node major, Python minor) pair in versions.json it resolves the
newest patch release of each runtime, the Debian base's digest and Bun's
newest release of its major, and writes a bake target for the image with
those as build args. Each image is labelled with a fingerprint of its inputs,
so `--skip-unchanged` can leave out the images whose published tag already
has them.

The fingerprint covers everything the image is built from: what this resolves
and pins, and the state of the Debian archive the build installs and upgrades
packages from (the checksums of the suites' package indexes), so an image is
rebuilt when Debian publishes a fix for it.

    python3 images/runtime/matrix.py --date 20261127 \\
        --repository localhost:5000/runtime --bake bake.json --list targets.json

Only the standard library is used. GITHUB_TOKEN, if set, is sent to the
GitHub API.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
ARCHES = {"amd64": "x86_64", "arm64": "aarch64"}
PLATFORMS = [f"linux/{arch}" for arch in ARCHES]
PBS_REPO = "astral-sh/python-build-standalone"
SOURCE = "https://github.com/encoredev/encore"


def fetch(url: str, headers: dict[str, str] | None = None, method: str = "GET"):
    request = urllib.request.Request(url, headers=headers or {}, method=method)
    request.add_header("User-Agent", "encore-runtime-images")
    return urllib.request.urlopen(request, timeout=60)


def fetch_json(url: str, headers: dict[str, str] | None = None):
    with fetch(url, headers) as response:
        return json.load(response)


def github(path: str):
    headers = {"Accept": "application/vnd.github+json"}
    token = os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    return fetch_json(f"https://api.github.com/{path}", headers)


def node_versions(majors: list[str]) -> dict[str, str]:
    """The newest release of each Node major."""
    releases = fetch_json("https://nodejs.org/dist/index.json")
    newest: dict[str, str] = {}
    for release in releases:  # newest first
        version = release["version"].lstrip("v")
        major = version.split(".")[0]
        if major in majors and major not in newest and "linux-arm64" in release["files"]:
            newest[major] = version
    missing = sorted(set(majors) - set(newest))
    if missing:
        sys.exit(f"no Node release for {', '.join(missing)}")
    return newest


def python_versions(minors: list[str]) -> tuple[str, dict[str, str]]:
    """The latest python-build-standalone release and, for each minor (`3.14`
    or free-threaded `3.14t`), the newest stable patch it has a stripped
    install_only build of for every architecture."""
    release = github(f"repos/{PBS_REPO}/releases/latest")["tag_name"]
    url = f"https://github.com/{PBS_REPO}/releases/download/{release}/SHA256SUMS"
    with fetch(url) as response:
        names = [line.split()[-1] for line in response.read().decode().splitlines() if line]
    pattern = re.compile(
        rf"^cpython-(3\.\d+)\.(\d+)\+{release}-(\w+)-unknown-linux-gnu-"
        r"(freethreaded-)?install_only_stripped\.tar\.gz$"
    )
    builds: dict[tuple[str, int], set[str]] = {}
    for name in names:
        match = pattern.match(name)
        if not match:
            continue
        minor, patch, arch, free_threaded = match.groups()
        key = (minor + ("t" if free_threaded else ""), int(patch))
        builds.setdefault(key, set()).add(arch)
    newest: dict[str, str] = {}
    for minor in minors:
        patches = [
            patch
            for (have, patch), arches in builds.items()
            if have == minor and arches >= set(ARCHES.values())
        ]
        if not patches:
            sys.exit(f"python-build-standalone {release} has no Linux build of Python {minor}")
        newest[minor] = f"{minor.rstrip('t')}.{max(patches)}"
    return release, newest


def bun_version(major: str) -> str:
    """The newest Bun release of `major`."""
    for release in github("repos/oven-sh/bun/releases?per_page=30"):
        tag = release["tag_name"]
        if release["prerelease"] or not tag.startswith(f"bun-v{major}."):
            continue
        return tag.removeprefix("bun-v")
    sys.exit(f"no Bun {major} release")


def debian_archive_state(base: str) -> str:
    """A digest of the package indexes of the Debian suites the build installs
    and upgrades from (`trixie`, `trixie-updates`, `trixie-security` for
    `debian:trixie-slim`), from each suite's InRelease: it changes when a
    package in them does, and not when the archive is only re-signed."""
    codename = base.split(":")[1].split("@")[0].removesuffix("-slim")
    suites = [
        f"https://deb.debian.org/debian/dists/{codename}/InRelease",
        f"https://deb.debian.org/debian/dists/{codename}-updates/InRelease",
        f"https://security.debian.org/debian-security/dists/{codename}-security/InRelease",
    ]
    indexes = {f"main/binary-{arch}/Packages" for arch in ARCHES}
    state = hashlib.sha256()
    for url in suites:
        with fetch(url) as response:
            lines = response.read().decode().splitlines()
        in_sha256 = False
        found = set()
        for line in lines:
            if not line.startswith(" "):
                in_sha256 = line == "SHA256:"
                continue
            fields = line.split()
            if in_sha256 and len(fields) == 3 and fields[2] in indexes:
                state.update(f"{url} {fields[2]} {fields[0]}\n".encode())
                found.add(fields[2])
        if found != indexes:
            sys.exit(f"{url} lists no checksum for {', '.join(sorted(indexes - found))}")
    return state.hexdigest()


def hub_token(repository: str) -> str:
    url = (
        "https://auth.docker.io/token?service=registry.docker.io"
        f"&scope=repository:{repository}:pull"
    )
    return fetch_json(url)["token"]


def hub_repository(reference: str) -> tuple[str, str]:
    """A Docker Hub reference's repository and tag (`debian:trixie-slim` →
    `library/debian`, `trixie-slim`)."""
    name, _, tag = reference.partition(":")
    if "/" not in name:
        name = f"library/{name}"
    return name, tag or "latest"


INDEX_TYPES = ", ".join(
    [
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    ]
)


def hub_digest(reference: str) -> str:
    """The digest a Docker Hub tag points at."""
    repository, tag = hub_repository(reference)
    headers = {"Authorization": f"Bearer {hub_token(repository)}", "Accept": INDEX_TYPES}
    url = f"https://registry-1.docker.io/v2/{repository}/manifests/{tag}"
    with fetch(url, headers, method="HEAD") as response:
        return response.headers["Docker-Content-Digest"]


def published_fingerprint(repository: str, tag: str) -> str | None:
    """The fingerprint label of the published `repository:tag`, if it is
    published (on Docker Hub)."""
    repository, _ = hub_repository(f"{repository}:{tag}")
    token = hub_token(repository)
    base = f"https://registry-1.docker.io/v2/{repository}"
    headers = {"Authorization": f"Bearer {token}", "Accept": INDEX_TYPES}
    try:
        manifest = fetch_json(f"{base}/manifests/{tag}", headers)
    except urllib.error.HTTPError as error:
        # Docker Hub answers 401 for a repository that doesn't exist yet.
        if error.code in (401, 404):
            return None
        raise
    if "manifests" in manifest:
        image = next(
            m for m in manifest["manifests"] if m.get("platform", {}).get("os") == "linux"
        )
        manifest = fetch_json(f"{base}/manifests/{image['digest']}", headers)
    config = fetch_json(
        f"{base}/blobs/{manifest['config']['digest']}", {"Authorization": f"Bearer {token}"}
    )
    labels = (config.get("config") or {}).get("Labels") or {}
    return labels.get("dev.encore.runtime.fingerprint")


# Each pair's images: as nonroot (65532), the default tags, and as root, the
# `-root` ones. Each is the Dockerfile's stage of its name.
USERS = ["nonroot", "root"]


def tag_of(node: str, python: str, user: str) -> str:
    suffix = "-root" if user == "root" else ""
    return f"node{node}-python{python}{suffix}"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--date", required=True, help="the dated tags' suffix, YYYYMMDD")
    parser.add_argument("--repository", help="where to tag the images (default: versions.json's)")
    parser.add_argument("--bake", required=True, type=Path, help="the bake file to write")
    parser.add_argument("--list", type=Path, help="a JSON list of the targets, to write")
    parser.add_argument(
        "--skip-unchanged",
        action="store_true",
        help="leave out images whose published tag has the same inputs",
    )
    parser.add_argument(
        "--only", help="comma-separated tags to build, e.g. node24-python3.14,node24-python3.14-root"
    )
    args = parser.parse_args()
    if not re.fullmatch(r"\d{8}", args.date):
        sys.exit("--date takes YYYYMMDD")

    versions = json.loads((HERE / "versions.json").read_text())
    published = versions["repository"]
    repository = args.repository or published
    debian = f"{versions['debian']}@{hub_digest(versions['debian'])}"
    archive = debian_archive_state(versions["debian"])
    bun = bun_version(versions["bun"])
    bun_image = f"oven/bun:{bun}"
    bun_image = f"{bun_image}@{hub_digest(bun_image)}"
    nodes = node_versions(versions["node"]["versions"])
    pbs_release, pythons = python_versions(versions["python"]["versions"])
    dockerfile = hashlib.sha256((HERE / "Dockerfile").read_bytes()).hexdigest()
    only = set(args.only.split(",")) if args.only else None

    targets: dict[str, dict] = {}
    listed = []
    for node_major in versions["node"]["versions"]:
        for python_minor in versions["python"]["versions"]:
            for user in USERS:
                tag = tag_of(node_major, python_minor, user)
                if only is not None and tag not in only:
                    continue
                build_args = {
                    "DEBIAN": debian,
                    "BUN_IMAGE": bun_image,
                    "NODE_VERSION": nodes[node_major],
                    "PYTHON_VERSION": pythons[python_minor],
                    "PYTHON_FREE_THREADED": "true" if python_minor.endswith("t") else "false",
                    "PBS_RELEASE": pbs_release,
                    # Debian's package indexes, which the image's packages are
                    # installed and upgraded from: an input of the build, so a
                    # cached apt layer isn't reused once Debian has a fix.
                    "DEBIAN_ARCHIVE": archive,
                }
                inputs = {**build_args, "dockerfile": dockerfile, "user": user}
                fingerprint = hashlib.sha256(
                    json.dumps(inputs, sort_keys=True).encode()
                ).hexdigest()
                if args.skip_unchanged and published_fingerprint(published, tag) == fingerprint:
                    print(f"{tag}: unchanged, skipped", file=sys.stderr)
                    continue
                print(
                    f"{tag}: node {nodes[node_major]}, python {pythons[python_minor]}, bun {bun}",
                    file=sys.stderr,
                )
                name = tag.replace(".", "_")
                dated = f"{tag}-{args.date}"
                targets[name] = {
                    "context": str(HERE),
                    "dockerfile": "Dockerfile",
                    # The Dockerfile's stage of the same name.
                    "target": user,
                    "platforms": PLATFORMS,
                    "args": build_args,
                    "tags": [f"{repository}:{tag}", f"{repository}:{dated}"],
                    "labels": {
                        "org.opencontainers.image.title": f"Encore runtime ({tag})",
                        "org.opencontainers.image.description": (
                            "Debian 13 with Node, Python and Bun: the base of Encore's "
                            "images of services that set no base image of their own."
                        ),
                        "org.opencontainers.image.source": SOURCE,
                        "org.opencontainers.image.vendor": "encore.dev",
                        "org.opencontainers.image.version": dated,
                        "dev.encore.runtime.node": nodes[node_major],
                        "dev.encore.runtime.python": pythons[python_minor]
                        + ("t" if python_minor.endswith("t") else ""),
                        "dev.encore.runtime.bun": bun,
                        "dev.encore.runtime.debian": debian,
                        "dev.encore.runtime.user": user,
                        "dev.encore.runtime.fingerprint": fingerprint,
                    },
                }
                listed.append(
                    {
                        "target": name,
                        "tag": tag,
                        "dated": dated,
                        "node": node_major,
                        "python": python_minor,
                        "user": user,
                    }
                )

    bake = {"group": {"default": {"targets": list(targets)}}, "target": targets}
    args.bake.write_text(json.dumps(bake, indent=2) + "\n")
    if args.list:
        args.list.write_text(json.dumps(listed, indent=2) + "\n")


if __name__ == "__main__":
    main()
