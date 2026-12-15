# CLI releases

Release orchestration lives in `encoredev/releaser`, in the **Release v2 CLI**
workflow (`release-v2.yml`). Enter an alpha/beta version to prepare and push the
release branch, or supply `source_sha` to use an already prepared commit.
Releaser validates the version, builds that commit, and creates the release tag
when publishing. Existing tags must match that commit. No manual tagging is
needed.

**Nightly v2 CLI** (`nightly-v2.yml`) runs at 02:00 UTC or on manual dispatch.
When `main` has changed since the last nightly, it takes the highest stable
CLI tag (v2 or later), increments the minor version, resets the patch to zero,
and appends the UTC date. For example, `v2.0.6` produces
`v2.1.0-nightly.20261215` on December 15, 2026. The shared release workflow
uses that version throughout the build, leaving the Cargo version on `main`
unchanged. Its `deploy-others` step updates Homebrew,
the website, and Nix, then moves the `nightly` marker on success. Nightlies use
the same `stable` deployment environment as alpha/beta releases.
Branch/tag pushes do not start publication here.

Automatic alpha/beta preparation saves the pushed SHA in a `prepared-source`
artifact. Reruns reuse that commit. If the artifact is missing or expired,
start a fresh run with the prepared SHA.

This repository retains `.github/workflows/dist.yml`, a reusable build-only
workflow. Its caller supplies the exact source SHA, release metadata, and a source
checkout token. The archives bundle no Go toolchain: Go services build with the
`go` on `PATH`. The workflow builds and verifies
four archives and uploads them as artifacts to the caller's workflow run.
One additional job builds and verifies the `@encore.dev/sdk` and
`@encore.dev/framework` (the TypeScript API Framework) npm tarballs from that same
source SHA and release version, uploading them as the `npm-packages` artifact.
`@encore.dev/framework` peer-depends on the `@encore.dev/sdk` of the same version, so
the check installs the two together. Neither carries a native module: the
`runtime/ts` component does (below). Releaser publishes the packages to npm
directly, under the release's `alpha`, `beta` or `nightly` tag.

## Components

The CLI archives hold the CLI and the Go SDK's sources, and nothing optional:
the runtimes, the image binaries and Postgres are *components*, which the CLI
downloads when something needs them (`encore_lib::components`, `encore
component`). It downloads them from `gs://encore-optional/v2/` (public, as
`https://storage.googleapis.com/encore-optional/v2`), checking each against a
SHA-256 it knows:

| Path under `encore-optional/v2/` | What | Checked against |
|---|---|---|
| `components/<name>/<tag>/<os>-<arch>.tar.gz` | a release component, built with the CLI: `runtime/go`, `runtime/ts`, `runtime/ts-gateway`, `runtime/python`, `runtime/python-gateway` (all five platforms) and `image-bins` (Linux) | the release's manifest, below |
| `components/<name>/<tag>/<os>-<arch>.from-<base-tag>.zst` | optional direct patch from an installed stable release to this one | patch and reconstructed tar SHA-256 and size in the release manifest |
| `components/release/<tag>.json` | the release's component manifest, with archive checksums, sizes and any available deltas per platform | — (the CLI downloads it once and keeps it) |
| `components/<name>/<version>/<os>-<arch>.tar.gz` | a pinned component, built elsewhere: `postgres`, from `gs://encore-releases2/encore-postgres/<version>/` | `components.toml`, compiled into the CLI |
| `components/protoc-gen/<go\|es\|py>/<version>/<os>-<arch>.<tar.gz\|zip>` | a protoc plugin the client generators run (encore_parser ADR 0019), built by the release from its pinned upstream release (below) | `components.toml`, compiled into the CLI |

Two pinned components aren't copied there: the CLI downloads them from where
they are published, as their pins' `url`s say. `browser/chromium` is Chrome for
Testing's. `encore-v1`, the Encore v1 that the CLI runs Encore v1 apps' commands
on (an `encore.app` and no `encore.app.json`; see `crates/encore_cli/src/v1.rs`),
is Encore v1's own release archives, which the releaser's v1 release workflow
publishes. A release pins the latest Encore v1 as it builds: `dist.yml`'s
`encore-v1` job runs `.github/scripts/pin-encore-v1.py --write`, which finds the
latest GitHub release of encoredev/encore, downloads its archives, checks each
against the SHA-256 S3 stored for it at upload, and rewrites the `[encore-v1]` table of `components.toml`; the `dist` jobs
build with that file. The releaser's `release-v2.yml` resolves the release and
reads those checksums from S3's API (`cmd/encore-v1-checksums`), and passes
them as `dist.yml`'s `encore_v1_version` and `encore_v1_checksums` inputs.
Without them (a run from before that), the release is the latest and the
checksums are the ones the releaser published in encoredev/homebrew-tap's
formula, which has none for Windows: that archive is then pinned as
downloaded. A `dev` build keeps the pin committed, which
`pin-encore-v1.py --write` updates.

`dist.yml` lays all of that out: `cargo xtask dist` packs each target's
runtimes into `dist/components/<name>/<os>-<arch>.tar.gz` with a manifest
fragment, the `image-bins` job packs its binaries the same way (`cargo xtask
pack-component`), the `protoc-plugins` job builds the protoc plugins'
archives (`.github/scripts/components.py build`), and the `components` job
merges the fragments into the release's manifest, puts each archive under its
tag, copies the pinned archives `components.toml` lists from
`encore-releases2`, and takes the protoc plugins' from `protoc-plugins`, all
checked against the pins (`components.py pinned`). Its `components` artifact
holds `components/…` as it is to be published. The plugins are built in a job
of their own because building `protoc-gen-es` runs npm and Node.js, and the
`components` job can mint its Google Cloud identity (`id-token: write`):
nothing a build tool runs may reach that credential.

**What the releaser does,** in `release-v2.yml`'s `publish-components` job,
before it publishes the release (a CLI that can't download its components can't
start a database or run a service): it downloads the `components` artifact of
the `dist.yml` run, checks it (`cmd/upload-components`: the manifest is the
release's and lists every release component for every platform, and every
archive matches it), and uploads it to `gs://encore-optional/v2/`: the archives
first and the manifest last. A pinned archive is uploaded only if it isn't
there already: an earlier release may have published it, and the `components`
job checked its contents against the pins. A rerun replaces a release's
components only while its GitHub release doesn't exist, since a rebuilt
archive's checksum differs from the one a CLI may have kept.

**Direct deltas.** Before publishing a stable v2 manifest, the releaser
lists the previous eight stable v2 tags in `components/release/` by semantic
version. For each release component and platform it checks each base archive
against that tag's manifest and runs `zstd -5 --patch-from`. It uploads only
patches smaller than 80% of the full download. A missing tool, missing base or
failed patch upload leaves the full archive available. A rerun with the same
archives keeps the original manifest and patches.

The reference is the concatenation of regular files sorted by slash-separated
relative path, excluding the store's `.component.json` and `.last-used`.
The result is the exact target tar before gzip, including file names and
permissions. Both the reference and the target are limited to 256 MiB.
Each entry in an artifact's optional `deltas` array identifies the base by
`from` and `from-sha256` (tag and archive digest), the patch by `size` and
`sha256`, and the result by `tar-size` and `tar-sha256`.

The CLI tries the smallest patch matching an installed base. It checks the
patch and the reconstructed tar before unpacking into a fresh directory.
With no matching base or on any patch failure it downloads the full archive.
It never chains patches. Older CLIs ignore the extra manifest field.

The identities involved already have what they need: the `components` job
reads `encore-releases2/encore-postgres/` as the `dist` job did to bundle
Postgres, and `publish-components` writes `encore-optional/v2/` as
`publish-image-bins` does. Once this has shipped, the releaser stops passing
`encore_postgres_version` (now ignored), and once no CLI from before
components is in use, stops uploading the `image-bin-*` artifacts' runtimes;
`dist.yml` still produces them until then.

Merge order: the releaser's change first, so that the first release built
from this repository's components change publishes its components; then this
repository's.

Pinning another Postgres build: publish it with the releaser's postgres
workflow, change `components.toml` (the version, each platform's SHA-256 and
size; `python3 .github/scripts/components.py check-pins` compares them with
the `.sha256` files beside the archives), and release.

**The protoc plugins** (`protoc-gen/go`, `protoc-gen/es`, `protoc-gen/py`) are
pinned to upstream releases, and their archives are built from those by
`components.py build`, the same bytes wherever it runs, so that the pins in
`components.toml` hold for the release that builds them:

- `protoc-gen/go`: protobuf-go's GitHub release archives as they are
  (`protoc-gen-go.v<version>.<os>.<arch>.tar.gz`, a zip for Windows), the
  binary at their root. Their SHA-256s are upstream's.
- `protoc-gen/es`: `@bufbuild/protoc-gen-es` installed with npm from the
  lockfile in `.github/components/protoc-gen-es`, and bundled by esbuild
  (pinned there too) into one script, `protoc-gen-es.cjs`, with `typescript`
  and `@typescript/vfs`, which the plugin never uses, stubbed. Run with the
  app's Node.js (22 or later) or Bun.
- `protoc-gen/py`: the wheels `.github/components/protoc-gen-py/wheels.txt`
  lists, each checked against its SHA-256 and unzipped side by side
  (`protoc_gen_py/`, `protobuf/`, `typing_extensions.py` and their
  `.dist-info`). Run with the app's Python (3.11 or later).

The two that are not native are one archive for every platform, which
`components.toml` lists under each platform with one SHA-256, as the manifest
has no platform-independent artifact. An archive is packed sorted, with no
times or owners, and gzipped by Python's zlib at level 9: a zlib that deflates
otherwise (zlib-ng, as some distributions ship) packs another archive, which
the check against the pins refuses.

Pinning another version: change the version in `components.toml` (and for
`protoc-gen/es` the recipe's `package.json`, then its lockfile with `npm
install --package-lock-only`; for `protoc-gen/py` the wheels), print the new
pins with `python3 .github/scripts/components.py build protoc-gen/<x> --to
<dir> --print-pins`, and release. Each pairs with the protobuf runtime the
SDKs require (ADR 0019, "Versions"): raise both together.

Development and CI have nothing published to download them from:
`cargo xtask stage-components` builds them the same way, checked against the
pins, and installs them into a component store (`ENCORE_COMPONENTS_DIR`,
else `target/components`), where `encore_clientgen`'s tests find them; `--store
"$(encore component path)"` stages them for a development daemon.

A development build (`RELEASE_CHANNEL` `dev`, as `latest-v2.yml` builds)
has no release to download its release components from, so `cargo xtask dist`
bundles them in the archive's own `components/`, laid out as the CLI installs
them (`components/<name>/dev/<os>-<arch>/`), which the CLI reads first. It
still downloads its pinned components, from where releases publish them.

The caller owns GitHub/S3 publication and downstream deployment. See
`releaser/docs/releases-v2.md` for sequencing, credentials, private-workflow
access, and the IaC grant required before enabling the moved pipeline.

Rolling builds run through `latest-v2.yml` on pushes to `main` or manual
runs on that branch. They reuse `dist.yml` with version
`v<CLI base version>-dev.<run number>` and upload the four distribution archives
and the npm tarballs to `gs://encore-releases2/latest-v2/<source SHA>/`. Their
archives bundle their release components (above); they publish no components.
For this `dev` channel only, `dist.yml` also builds the Rust SDK crates and
bundles them, the npm tarballs and the Python wheel into each archive's `sdk/`:
nothing of a dev version is published, so a dev CLI depends apps on these
instead. Releases bundle none and depend apps on the registries' packages.
`cargo xtask dist` and `cargo xtask pack-npm` generate a `.sha256` sidecar
containing the bare hex digest for each archive. The rolling upload job verifies
these checksums before uploading. npm packages
live under `npm/`; archive names are the same as the `dist.yml` artifacts.
After every upload succeeds, `latest-v2/COMMIT` is updated with the source SHA.
Consumers should read that pointer once, then fetch artifacts from that SHA's
folder. These builds do not publish numbered releases or deploy packages.

Encore v2 is the `main` branch of encoredev/encore. Encore v1 is the `v1`
branch, with workflows of its own, among them `latest-release.yml`, which
uploads v1's rolling builds from the `latest` environment. The upload job here
runs in the `latest-v2` environment instead: configure it to allow only `main`,
apply the `../iac` grants (for the `encore` repository: `LatestV2Releases` in
that environment, `ReadEncoreGo`, `ReadDevdash`, `ReadPostgres` and
`ReadClickhouse`; `ReadLatestV2Releases` for platform), and expose the
organization `GCP_WIF_PROVIDER` variable to the repository. Platform still consumes the v1 `latest/` folder;
using v2 requires adapting its consumer to the v2 archive contents (which do
not include the v1 supervisor).

Like the existing encore rolling workflow, reruns can overwrite the same SHA's
artifacts and move the pointer to an older commit. This flow does not provide immutable or idempotent builds.
Concurrency finishes the active run but may replace pending runs during a burst
of pushes, so not every intermediate commit is guaranteed a build.
