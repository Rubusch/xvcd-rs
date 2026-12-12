#!/usr/bin/env bash
# Build the xvcd-rs .deb (binary + systemd unit) for one Debian architecture,
# inside the container defined next to this script (image: xvcd-rs-build).
#
#   ./build-deb.sh              # arm64 (Raspberry Pi OS 64-bit JTAG hosts)
#   ./build-deb.sh amd64
#   SRC=/path/to/repo OUT=/tmp/debs ./build-deb.sh arm64
#
# The package is built from a *copy* of the repository under /work, because
# dpkg-buildpackage (a) writes its artifacts to the parent of the source
# directory and (b) finishes by running dh_clean, which must not touch the
# checkout. Artifacts land in OUT, outside the repository, so nothing of a
# package build is ever committed.
#
# debian/rules drives the rest: DEB_HOST_ARCH is mapped to a Rust target
# triple (arm64 -> aarch64-unknown-linux-gnu), cross builds skip `cargo test`
# and ship an explicit runtime dependency list instead of dpkg-shlibdeps
# output. -d: cargo/rustc come from rustup, not from Debian packages.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="${SRC:-$(cd "$HERE/.." && pwd)}"
OUT="${OUT:-$(dirname "$SRC")/xvcd-rs-deb}"
IMAGE="xvcd-rs-build:latest"
ARCH="${1:-${ARCH:-arm64}}"

docker build -t "$IMAGE" "$HERE" > /tmp/xvcd-rs-imagedocker-build.log 2>&1 \
  || { tail -n 30 /tmp/xvcd-rs-imagedocker-build.log; exit 1; }
echo "image ok ($IMAGE)"

mkdir -p "$OUT"
exec docker run --rm \
  -v "$SRC":/src:ro \
  -v "$OUT":/out \
  -v xvcd-rs-cargo-registry:/usr/local/cargo/registry \
  -v xvcd-rs-cargo-git:/usr/local/cargo/git \
  "$IMAGE" bash -ec "
    set -x
    rm -rf /work && mkdir -p /work/xvcd-rs
    tar -C /src --exclude=./xvcd-rs/target --exclude=./.git --exclude=./docker \
        -cf - . | tar -C /work/xvcd-rs -xf -
    cd /work/xvcd-rs
    dpkg-buildpackage -us -uc -b -d -a$ARCH > /tmp/deb-build.log 2>&1 \
      || { tail -n 80 /tmp/deb-build.log; exit 1; }
    cp -a /work/xvcd-rs_*.deb /work/*.buildinfo /work/*.changes /out/ 2>/dev/null || true
    ls -l /out/"
