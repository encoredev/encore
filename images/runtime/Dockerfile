# syntax=docker/dockerfile:1
#
# encoredotdev/runtime:node<N>-python<M>: Debian 13 with one Node major, one
# Python minor (free-threaded for a `t` one) and Bun, each on PATH where its own
# images keep it. It is the base of an image whose services set no base image
# of their own, whatever their languages (build ADR 0015). matrix.py resolves
# the build args; see README.md.
#
# Each runtime is fetched in a stage of its own and copied in last, so its
# layer is the same in every image of the matrix that holds it.

# The base and Bun's image, which matrix.py passes pinned to digests. They have
# no defaults, so the image can't be built from a tag that moves.
ARG DEBIAN
ARG BUN_IMAGE

FROM ${BUN_IMAGE} AS bun-image

FROM ${DEBIAN} AS fetch
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl xz-utils \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /fetch

FROM fetch AS bun
COPY --from=bun-image /usr/local/bin/bun /out/usr/local/bin/bun
RUN ln -s bun /out/usr/local/bin/bunx

# Node's official Linux build, checked against the release's SHASUMS256.txt.
FROM fetch AS node
ARG NODE_VERSION
ARG TARGETARCH
RUN set -eu; \
    case "$TARGETARCH" in amd64) arch=x64 ;; arm64) arch=arm64 ;; *) exit 1 ;; esac; \
    file="node-v${NODE_VERSION}-linux-${arch}.tar.xz"; \
    base="https://nodejs.org/dist/v${NODE_VERSION}"; \
    curl -fsSLO "$base/$file"; \
    curl -fsSLO "$base/SHASUMS256.txt"; \
    grep "  $file\$" SHASUMS256.txt | sha256sum -c -; \
    mkdir -p /out/usr/local/share/doc/node; \
    tar -xJf "$file" -C /out/usr/local --strip-components=1 --no-same-owner; \
    mv /out/usr/local/LICENSE /out/usr/local/share/doc/node/LICENSE; \
    rm -f /out/usr/local/CHANGELOG.md /out/usr/local/README.md

# A python-build-standalone build (the one uv installs), checked against the
# release's SHA256SUMS. Relocatable, so it is unpacked into /usr/local, where
# the official Python images keep theirs.
FROM fetch AS python
ARG PYTHON_VERSION
ARG PYTHON_FREE_THREADED=false
ARG PBS_RELEASE
ARG TARGETARCH
RUN set -eu; \
    case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; *) exit 1 ;; esac; \
    flavor=""; if [ "$PYTHON_FREE_THREADED" = true ]; then flavor="freethreaded-"; fi; \
    file="cpython-${PYTHON_VERSION}+${PBS_RELEASE}-${arch}-unknown-linux-gnu-${flavor}install_only_stripped.tar.gz"; \
    base="https://github.com/astral-sh/python-build-standalone/releases/download/${PBS_RELEASE}"; \
    curl -fsSLO "$base/$file"; \
    curl -fsSL "$base/SHA256SUMS" -o SHA256SUMS; \
    grep "  $file\$" SHA256SUMS | sha256sum -c -; \
    mkdir -p /out/usr/local; \
    tar -xzf "$file" -C /out/usr/local --strip-components=1 --no-same-owner; \
    cd /out/usr/local/bin; \
    minor="${PYTHON_VERSION%.*}"; \
    suffix=""; if [ "$PYTHON_FREE_THREADED" = true ]; then suffix=t; fi; \
    test -x "python${minor}${suffix}"; \
    for name in python python3; do [ -e "$name" ] || ln -s "python${minor}${suffix}" "$name"; done; \
    for name in pip pip3; do [ -e "$name" ] || ln -s "pip${minor}" "$name"; done

# The image as root: the `-root` tags. The base's packages are upgraded, so a
# Debian security fix is in the next build rather than the next Debian image.
# /etc/ssl/cert.pem is OpenSSL's default CA file, which python-build-standalone's
# OpenSSL reads too; Debian keeps the bundle elsewhere. The nonroot user is
# distroless's (65532), which Go and Rust services ran as before runtime images.
# Node's own builds from 26 on link libatomic, which debian-slim leaves out.
FROM ${DEBIAN} AS root
# The state of Debian's package indexes (matrix.py): unused but as an input of
# the RUN below, so a builder's cached apt layer isn't reused once it changes.
ARG DEBIAN_ARCHIVE
RUN apt-get update \
 && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends ca-certificates libatomic1 tzdata \
 && rm -rf /var/lib/apt/lists/* /var/log/apt /var/log/dpkg.log /var/cache/ldconfig/aux-cache \
 && ln -s certs/ca-certificates.crt /etc/ssl/cert.pem \
 && groupadd --system --gid 65532 nonroot \
 && useradd --system --uid 65532 --gid 65532 --home-dir /home/nonroot --create-home \
      --shell /usr/sbin/nologin nonroot
ENV LANG=C.UTF-8
COPY --from=bun /out/ /
COPY --from=python /out/ /
COPY --from=node /out/ /

# The image as nonroot, by number, so a runtime can tell it isn't root without
# reading /etc/passwd: the default tags. HOME is set rather than left to the
# runtime, which not every one derives from /etc/passwd.
FROM root AS nonroot
ENV HOME=/home/nonroot
USER 65532:65532
