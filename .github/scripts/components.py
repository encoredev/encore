#!/usr/bin/env python3
"""Lays out a release's components for publishing (see .github/RELEASES.md).

  release --tag v2.0.0-beta.8 --from DIR --to OUT
      Merges the fragments `cargo xtask dist` and `cargo xtask pack-component`
      wrote (DIR/**/fragment-*.json) into the release manifest the CLI reads,
      OUT/components/release/<tag>.json, and copies each archive they list,
      checked, to OUT/components/<name>/<tag>/<platform>.tar.gz.

  pinned --to OUT [--platform PLATFORM]
      Copies the archives components.toml pins and Encore serves itself (an
      artifact without a `url` of its own), checked against the pins, from
      where they are built to OUT/components/<name>/<version>/<platform>.<ext>:
      from gs://encore-releases2, which needs gcloud, authenticated to read
      it. Those of the BUILDS below must be in OUT already, from `build`, and
      are checked again: they are built apart from any credential, since
      building them runs npm and Node.js.

  build NAME... --to OUT [--print-pins]
      Builds the archives of the named components of BUILDS (protoc-gen/go,
      protoc-gen/es, protoc-gen/py), checked against the pins, to
      OUT/components/<name>/<version>/<platform>.<ext>. With --print-pins,
      prints what to pin instead of checking: for a new version.

  stage [NAME...] [--store DIR]
      Builds the named components of BUILDS (all of them by default), checked
      against the pins, and installs each for this machine's platform into
      the component store DIR (by default $ENCORE_COMPONENTS_DIR), as the CLI
      would install it from the download location: for development and CI,
      which have no published archive to download.

  check-pins
      Checks components.toml's pins against the `.sha256` files published
      beside the archives in gs://encore-releases2. Needs gcloud.

  pin NAME VERSION [--platforms P,...]
      Pins the component NAME (one SOURCES knows) to VERSION in
      components.toml: its `version`, and an artifact per platform with the
      SHA-256 of the `.sha256` file published beside the archive and the
      archive's size. The platforms are those the component is pinned for
      now, unless given. Needs gcloud.

OUT is then uploaded as is to gs://encore-optional/v2/, where the CLI
downloads components from.

Building protoc-gen/es needs Node.js 22 or later and npm; the others only
download. Every built archive is reproducible: its files are those of the
pinned upstream releases, laid out and packed the same way every time
(sorted, with no times or owners, gzipped with zlib at level 9), so that it
matches its pin wherever it is built; a zlib that deflates differently
(zlib-ng) would build another archive, which the check refuses.

Python 3.11 or later; the standard library only.
"""

import argparse
import gzip
import hashlib
import io
import json
import os
import pathlib
import platform as host
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import urllib.request
import zipfile

REPO = pathlib.Path(__file__).resolve().parents[2]

# Where each pinned component Encore serves itself is built, by name: a
# format string taking the version and the platform. An extension's version
# is <its own>+<its parent's>, as in the store, which it also takes apart, as
# {own} and {parent}.
SOURCES = {
    "postgres": "gs://encore-releases2/encore-postgres/{version}/{platform}.tar.gz",
    # encoredev/postgres's encore/postgis.sh, for a Postgres build, published
    # under that build's by the releaser's postgres workflow (cmd/postgis).
    "postgres/postgis": "gs://encore-releases2/encore-postgres/{parent}/postgis/{own}/{platform}.tar.gz",
    # encoredev/clickhouse (encore/dist.sh), published by the releaser's
    # clickhouse workflow (cmd/clickhouse).
    "clickhouse": "gs://encore-releases2/encore-clickhouse/{version}/{platform}.tar.gz",
}


def source_of(name: str, version: str, platform: str) -> str:
    """Where the archive of component name at version (as the store has it)
    for platform is built."""
    own, _, parent = version.partition("+")
    return SOURCES[name].format(version=version, own=own, parent=parent, platform=platform)

# What each component's recipe is kept in.
RECIPES = REPO / ".github" / "components"


def sha256(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fail(message: str) -> None:
    print(f"components.py: {message}", file=sys.stderr)
    sys.exit(1)


def release(tag: str, source: pathlib.Path, out: pathlib.Path) -> None:
    if not tag.startswith("v"):
        fail(f"the release tag must start with v, not {tag!r}")
    fragments = sorted(source.rglob("fragment-*.json"))
    if not fragments:
        fail(f"no fragment-*.json under {source}")
    manifest: dict = {"tag": tag, "components": {}}
    for path in fragments:
        fragment = json.loads(path.read_text())
        for name, by_platform in fragment["components"].items():
            for platform, artifact in by_platform.items():
                # An archive is beside its fragment, in components/ layout.
                archive = path.parent / name / f"{platform}.tar.gz"
                if not archive.is_file():
                    fail(f"{path} lists {name} for {platform}, but {archive} is missing")
                actual = sha256(archive)
                if actual != artifact["sha256"]:
                    fail(f"{archive} is {actual}, not the {artifact['sha256']} {path} lists")
                listed = manifest["components"].setdefault(name, {})
                if platform in listed and listed[platform] != artifact:
                    fail(f"{name} for {platform} is listed twice, differently")
                listed[platform] = {"sha256": artifact["sha256"], "size": artifact["size"]}
                dest = out / "components" / name / tag / f"{platform}.tar.gz"
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(archive, dest)
    path = out / "components" / "release" / f"{tag}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    count = sum(len(p) for p in manifest["components"].values())
    print(f"{path}: {count} archives of {len(manifest['components'])} components")


def pins() -> list[tuple[str, str, str, dict]]:
    """Each pinned archive: (name, directory version, platform, artifact)."""
    with (REPO / "components.toml").open("rb") as f:
        root = tomllib.load(f)
    found: list = []

    def walk(name: str, table: dict, parent_version: str | None) -> None:
        version = table.get("version")
        if isinstance(version, str):
            entries = [table] + list(table.get("previous", []))
            for entry in entries:
                v = entry["version"]
                dir_version = f"{v}+{parent_version}" if parent_version else v
                for platform, artifact in entry.get("artifacts", {}).items():
                    found.append((name, dir_version, platform, artifact))
        for key, value in table.items():
            if isinstance(value, dict) and key != "artifacts":
                walk(f"{name}/{key}", value, version if isinstance(version, str) else None)

    for key, value in root.items():
        if isinstance(value, dict):
            walk(key, value, None)
    return found


def gcloud(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["gcloud", "storage", *args], check=True, capture_output=True, text=True)


def download(url: str, dest: pathlib.Path) -> None:
    request = urllib.request.Request(url, headers={"User-Agent": "encore-components"})
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=120) as response, dest.open("wb") as f:
                shutil.copyfileobj(response, f)
            return
        except OSError as e:
            if attempt == 2:
                fail(f"downloading {url}: {e}")
            time.sleep(2 ** attempt)


def pack(src: pathlib.Path, archive: pathlib.Path) -> None:
    """Packs the files under src, at the archive's root, into the gzipped
    tarball archive, reproducibly: sorted, with no times or owners, and the
    modes only of what is executable."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for path in sorted(src.rglob("*"), key=lambda p: p.relative_to(src).as_posix()):
            rel = path.relative_to(src).as_posix()
            info = tarfile.TarInfo(rel)
            info.mtime = 0
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            if path.is_dir():
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                tar.addfile(info)
            else:
                info.mode = 0o755 if os.access(path, os.X_OK) else 0o644
                info.size = path.stat().st_size
                with path.open("rb") as f:
                    tar.addfile(info, f)
    with archive.open("wb") as f, gzip.GzipFile(filename="", mode="wb", fileobj=f, mtime=0, compresslevel=9) as gz:
        gz.write(buf.getvalue())


# protobuf-go's release archives, by platform as Encore names it.
GO_PLATFORMS = {
    "darwin-arm64": "darwin.arm64.tar.gz",
    "darwin-amd64": "darwin.amd64.tar.gz",
    "linux-arm64": "linux.arm64.tar.gz",
    "linux-amd64": "linux.amd64.tar.gz",
    "windows-amd64": "windows.amd64.zip",
}


def build_protoc_gen_go(version: str, platforms: list[str], out: pathlib.Path) -> None:
    """protoc-gen-go: protobuf-go's GitHub release archives as they are, the
    binary at their root (protoc-gen-go.exe in Windows's zip)."""
    for platform in platforms:
        if platform not in GO_PLATFORMS:
            fail(f"protobuf-go publishes no protoc-gen-go for {platform}")
        suffix = GO_PLATFORMS[platform]
        url = (
            "https://github.com/protocolbuffers/protobuf-go/releases/download/"
            f"v{version}/protoc-gen-go.v{version}.{suffix}"
        )
        ext = "zip" if suffix.endswith(".zip") else "tar.gz"
        download(url, out / f"{platform}.{ext}")


def build_protoc_gen_es(version: str, platforms: list[str], out: pathlib.Path) -> None:
    """protoc-gen-es: the npm package, installed from the recipe's lockfile
    and bundled with what it imports into protoc-gen-es.cjs, with TypeScript
    stubbed (bundle.mjs). The same archive for every platform."""
    recipe = RECIPES / "protoc-gen-es"
    locked = json.loads((recipe / "package.json").read_text())["dependencies"]["@bufbuild/protoc-gen-es"]
    if locked != version:
        fail(f"{recipe}/package.json has @bufbuild/protoc-gen-es {locked}, but {version} is pinned")
    with tempfile.TemporaryDirectory() as tmp:
        work = pathlib.Path(tmp) / "recipe"
        shutil.copytree(recipe, work, ignore=shutil.ignore_patterns("node_modules"))
        npm = shutil.which("npm") or fail("building protoc-gen/es needs npm")
        subprocess.run([npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=work, check=True, stdout=subprocess.DEVNULL)
        files = pathlib.Path(tmp) / "files"
        files.mkdir()
        subprocess.run(["node", "bundle.mjs", str(files / "protoc-gen-es.cjs")], cwd=work, check=True)
        archive = pathlib.Path(tmp) / "archive.tar.gz"
        pack(files, archive)
        for platform in platforms:
            shutil.copyfile(archive, out / f"{platform}.tar.gz")


def build_protoc_gen_py(version: str, platforms: list[str], out: pathlib.Path) -> None:
    """protoc-gen-py: the recipe's wheels, each checked against its SHA-256,
    installed (unzipped) side by side, as the directory the plugin is run
    with on its path. The same archive for every platform."""
    recipe = RECIPES / "protoc-gen-py" / "wheels.txt"
    wheels = [line.split() for line in recipe.read_text().splitlines() if line.strip() and not line.startswith("#")]
    if not any(url.endswith(f"/protoc_gen_py-{version}-py3-none-any.whl") for _, url in wheels):
        fail(f"{recipe} has no protoc-gen-py {version}, which is pinned")
    with tempfile.TemporaryDirectory() as tmp:
        files = pathlib.Path(tmp) / "files"
        files.mkdir()
        for digest, url in wheels:
            wheel = pathlib.Path(tmp) / url.rsplit("/", 1)[1]
            download(url, wheel)
            if sha256(wheel) != digest:
                fail(f"{url} is {sha256(wheel)}, not the {digest} {recipe} has")
            with zipfile.ZipFile(wheel) as z:
                z.extractall(files)
        archive = pathlib.Path(tmp) / "archive.tar.gz"
        pack(files, archive)
        for platform in platforms:
            shutil.copyfile(archive, out / f"{platform}.tar.gz")


# Pinned components Encore builds itself, from their upstream releases, by
# name: a function taking the version, the platforms the pin lists and a
# directory, which writes each platform's archive there as
# <platform>.<tar.gz|zip>.
BUILDS = {
    "protoc-gen/go": build_protoc_gen_go,
    "protoc-gen/es": build_protoc_gen_es,
    "protoc-gen/py": build_protoc_gen_py,
}


def built(
    name: str, out: pathlib.Path, check: bool = True, only: str | None = None
) -> list[tuple[str, pathlib.Path, dict]]:
    """Builds name's pinned archives into out/components/<name>/<version>/,
    checked against the pins unless check is false: for the platform only,
    when given. Each: (platform, archive, the artifact pinned)."""
    found = [(v, p, a) for n, v, p, a in pins() if n == name and only in (None, p)]
    if not found:
        fail(f"components.toml pins no {name}" + (f" for {only}" if only else ""))
    version = found[0][0]
    dest = out / "components" / name / version
    dest.mkdir(parents=True, exist_ok=True)
    BUILDS[name](version, [p for _, p, _ in found], dest)
    result = []
    for _, platform, artifact in found:
        ext = "zip" if artifact.get("format") == "zip" else "tar.gz"
        archive = dest / f"{platform}.{ext}"
        if check and (sha256(archive) != artifact["sha256"] or archive.stat().st_size != artifact["size"]):
            fail(
                f"{name} {version} for {platform} built as {sha256(archive)} "
                f"({archive.stat().st_size} bytes), not as pinned"
            )
        result.append((platform, archive, artifact))
    return result


def build(names: list[str], out: pathlib.Path, print_pins: bool) -> None:
    for name in names:
        if name not in BUILDS:
            fail(f"{name} is not built here: {', '.join(BUILDS)} are")
        for platform, archive, artifact in built(name, out, check=not print_pins):
            if print_pins:
                fmt = ', format = "zip"' if artifact.get("format") == "zip" else ""
                print(f'{platform} = {{ sha256 = "{sha256(archive)}", size = {archive.stat().st_size}{fmt} }}')
            else:
                print(f"{archive}")


def host_platform() -> str:
    os_name = {"Darwin": "darwin", "Linux": "linux", "Windows": "windows"}.get(host.system())
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "amd64", "AMD64": "amd64"}.get(host.machine())
    if not os_name or not arch:
        fail(f"no component is built for {host.system()} {host.machine()}")
    return f"{os_name}-{arch}"


def stage(names: list[str], store: pathlib.Path) -> None:
    platform = host_platform()
    for name in names or list(BUILDS):
        if name not in BUILDS:
            fail(f"{name} is not built here: {', '.join(BUILDS)} are")
        with tempfile.TemporaryDirectory() as tmp:
            for _, archive, artifact in built(name, pathlib.Path(tmp), only=platform):
                version = archive.parent.name
                dest = store.joinpath(*name.split("/"), version, platform)
                unpacking = dest.with_name(f".{platform}.staging")
                shutil.rmtree(unpacking, ignore_errors=True)
                unpacking.mkdir(parents=True)
                if archive.suffix == ".zip":
                    with zipfile.ZipFile(archive) as z:
                        z.extractall(unpacking)
                else:
                    with tarfile.open(archive) as t:
                        t.extractall(unpacking, filter="data")
                metadata = {
                    "name": name,
                    "version": version,
                    "platform": platform,
                    "sha256": artifact["sha256"],
                    "size": artifact["size"],
                    "installed": int(time.time()),
                }
                (unpacking / ".component.json").write_text(json.dumps(metadata, indent=2))
                shutil.rmtree(dest, ignore_errors=True)
                unpacking.rename(dest)
                print(f"{name} {version} staged in {dest}")


def pinned(out: pathlib.Path, only: str | None = None) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        for name, version, platform, artifact in pins():
            if only and platform != only:
                continue
            if artifact.get("url"):
                continue  # Downloaded from where it is published.
            if name in BUILDS:
                # Built by `build` before, where no credential is, and only
                # checked here.
                ext = "zip" if artifact.get("format") == "zip" else "tar.gz"
                archive = out / "components" / name / version / f"{platform}.{ext}"
                if not archive.is_file():
                    fail(f"{archive} is missing: build {name} into {out} first")
                if sha256(archive) != artifact["sha256"] or archive.stat().st_size != artifact["size"]:
                    fail(f"{archive} is {sha256(archive)} ({archive.stat().st_size} bytes), not as pinned")
                print(f"{archive} as pinned")
                continue
            if name not in SOURCES:
                fail(f"no source is known for {name}: add it to SOURCES")
            ext = "zip" if artifact.get("format") == "zip" else "tar.gz"
            source = source_of(name, version, platform)
            local = pathlib.Path(tmp) / f"{platform}.{ext}"
            gcloud("cp", source, str(local))
            actual = sha256(local)
            if actual != artifact["sha256"] or local.stat().st_size != artifact["size"]:
                fail(f"{source} is {actual} ({local.stat().st_size} bytes), not as pinned")
            dest = out / "components" / name / version / f"{platform}.{ext}"
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(local, dest)
            print(f"{dest} from {source}")


def check_pins() -> None:
    bad = 0
    for name, version, platform, artifact in pins():
        if artifact.get("url") or name not in SOURCES:
            continue  # Published elsewhere, or built (and checked) by `build`.
        source = source_of(name, version, platform)
        published = gcloud("cat", f"{source}.sha256").stdout.split()[0]
        ok = published == artifact["sha256"]
        bad += not ok
        print(f"{'ok ' if ok else 'BAD'} {name} {version} {platform}")
    if bad:
        fail(f"{bad} pin(s) don't match what is published")


def pin(name: str, version: str, platforms: list[str] | None) -> None:
    """Pins name, which is an extension's (postgres/postgis) as its table
    is nested ([postgres.postgis]), to version: an extension's own, built for
    the build of its parent that components.toml pins. Its table must have an
    artifacts table already."""
    if name not in SOURCES:
        fail(f"no source is known for {name}: add it to SOURCES")
    path = REPO / "components.toml"
    text = path.read_text()
    with path.open("rb") as f:
        table: object = tomllib.load(f)
    parent_version = None
    for key in name.split("/"):
        if isinstance(table, dict) and isinstance(table.get("version"), str):
            parent_version = table["version"]
        table = table.get(key) if isinstance(table, dict) else None
    section = name.replace("/", ".")
    if not isinstance(table, dict) or "version" not in table:
        fail(f"components.toml has no [{section}] with a version to change")
    if "artifacts" not in table:
        fail(f"[{section}] has no [{section}.artifacts] to replace: add one")
    platforms = platforms or list(table["artifacts"])
    if not platforms:
        fail(f"[{section}] is pinned for no platforms: pass --platforms")
    # As the store has it, which is where it's built
    stored = f"{version}+{parent_version}" if "/" in name else version

    lines = [f"[{section}.artifacts]"]
    for platform in platforms:
        source = source_of(name, stored, platform)
        digest = gcloud("cat", f"{source}.sha256").stdout.split()[0]
        size = int(gcloud("objects", "describe", source, "--format=value(size)").stdout.strip())
        lines.append(f'{platform} = {{ sha256 = "{digest}", size = {size} }}')
        print(f"{name} {stored} {platform}: {digest} ({size} bytes)")

    # The version line in [section], and the [section.artifacts] table, replaced
    # in place: comments, blank lines and the other tables stay as they are.
    # The artifacts table's entries end at the first line that isn't one.
    out: list[str] = []
    current = None
    in_artifacts = False
    for line in text.splitlines():
        stripped = line.strip()
        is_header = stripped.startswith("[") and stripped.endswith("]")
        if in_artifacts:
            if stripped and not stripped.startswith("#") and not is_header:
                continue
            in_artifacts = False
            if is_header:
                out.append("")
        if is_header:
            current = stripped.strip("[]")
            if current == f"{section}.artifacts":
                in_artifacts = True
                out.extend(lines)
                continue
        if current == section and stripped.startswith("version ="):
            line = f'version = "{version}"'
        out.append(line)
    path.write_text("\n".join(out) + "\n")
    with path.open("rb") as f:
        tomllib.load(f)  # Still TOML.


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    r = commands.add_parser("release")
    r.add_argument("--tag", required=True)
    r.add_argument("--from", dest="source", required=True, type=pathlib.Path)
    r.add_argument("--to", dest="out", required=True, type=pathlib.Path)
    p = commands.add_parser("pinned")
    p.add_argument("--to", dest="out", required=True, type=pathlib.Path)
    p.add_argument("--platform")
    b = commands.add_parser("build")
    b.add_argument("names", nargs="+")
    b.add_argument("--to", dest="out", required=True, type=pathlib.Path)
    b.add_argument("--print-pins", action="store_true")
    s = commands.add_parser("stage")
    s.add_argument("names", nargs="*")
    s.add_argument("--store", type=pathlib.Path, default=os.environ.get("ENCORE_COMPONENTS_DIR"))
    commands.add_parser("check-pins")
    n = commands.add_parser("pin")
    n.add_argument("name")
    n.add_argument("version")
    n.add_argument("--platforms", type=lambda s: s.split(","))
    args = parser.parse_args()
    if args.command == "release":
        release(args.tag, args.source, args.out)
    elif args.command == "pinned":
        pinned(args.out, args.platform)
    elif args.command == "pin":
        pin(args.name, args.version, args.platforms)
    elif args.command == "build":
        build(args.names, args.out, args.print_pins)
    elif args.command == "stage":
        if not args.store:
            fail("say where to stage them: --store, or ENCORE_COMPONENTS_DIR")
        stage(args.names, args.store.resolve())
    else:
        check_pins()


if __name__ == "__main__":
    main()
