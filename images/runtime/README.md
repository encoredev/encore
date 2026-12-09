# Encore runtime images

`encoredotdev/runtime:node<N>-python<M>`: Debian 13 (`debian:trixie-slim`) with
one Node.js major, one Python version and Bun. Every Encore service that sets no
base image of its own runs on one, whatever its language, so services of
different languages share a container (build ADR 0012).

| File | What it is |
|---|---|
| `versions.json` | The matrix: Node majors, Python versions (`t` for free-threaded), the defaults, Bun's major, the Debian base, the repository. The CLI compiles it in. |
| `Dockerfile` | One image of the matrix, from build args. |
| `matrix.py` | Resolves the matrix into a `docker buildx bake` file. |
| `smoke.sh` | The smoke test run in each image before it is published. |

## Layout

- Node: the official Linux build, unpacked into `/usr/local` (`node`, `npm`,
  `npx`, `corepack` where the release has it).
- Python: python-build-standalone's build (the one uv installs), unpacked into
  `/usr/local`, with `python`, `python3`, `pip` and `pip3` on `PATH`. A
  free-threaded image's `python` is `python3.Yt`.
- Bun: `/usr/local/bin/bun` and `bunx`, from `oven/bun`.
- `ca-certificates` and `tzdata`, `LANG=C.UTF-8`.
- The user is `nonroot`, uid and gid 65532, home `/home/nonroot` (the
  Dockerfile's `nonroot` stage). Each image has a `-root` variant that runs as
  root (the `root` stage), for services that need it.

The layout is what services rely on. It only grows: moving anything is a new
repository, not a new tag.

## Tags

- `node24-python3.14`: the newest build of the pair. It moves.
- `node24-python3.14-20261127`: the build of that day. It doesn't.
- `node24-python3.14-root` and `node24-python3.14-root-20261127`: the same as
  root.

Each image is labelled with the versions in it (`dev.encore.runtime.node`,
`.python`, `.bun`, `.debian`) and a fingerprint of its inputs
(`dev.encore.runtime.fingerprint`), and its user (`dev.encore.runtime.user`).

## Building

```sh
python3 images/runtime/matrix.py --date "$(date -u +%Y%m%d)" \
  --repository localhost:5000/runtime --bake bake.json --list targets.json
docker buildx bake -f bake.json --push
```

`matrix.py` resolves the newest patch release of each Node major
(nodejs.org's index), of each Python version (python-build-standalone's newest
release), and of Bun's major (oven-sh/bun's releases), and pins the Debian base
and Bun's image to their digests. The Dockerfile checks each download against
its release's checksums. `--skip-unchanged` leaves out the images whose
published tag has the same fingerprint, which covers the state of the Debian
suites' package indexes too, since the build upgrades and installs packages
from them. `--only node24-python3.14,...` builds
only those. `GITHUB_TOKEN`, if set, is sent to the GitHub API.

To smoke-test an image, mount the script and an Encore installation's
`runtimes/` for the image's platform (a release's `image-bin/linux-<arch>/runtimes`):

```sh
docker run --rm -v "$PWD/images/runtime/smoke.sh:/smoke.sh:ro" \
  -v "$RUNTIMES:/encore-runtimes:ro" localhost:5000/runtime:node24-python3.14t \
  sh /smoke.sh 24 3.14t nonroot
```

## Publishing

Releaser's `runtime-images` workflow builds the matrix weekly and on demand, into
a registry on the runner, smoke-tests and scans every image on both
platforms, then copies the tested images to Docker Hub and signs them. Changing
`versions.json` here changes what it builds, and what the CLI picks: publish an
added version before releasing a CLI that names it.
