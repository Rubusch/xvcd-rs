#!/usr/bin/env bash
# Run cargo for xvcd-rs inside the container image built from this directory.
# Bind-mounts the repository at /src; the cargo caches live in named volumes.
#
#   ./build.sh                       # release aarch64 build (default CMD)
#   ./build.sh cargo test            # native tests (into xvcd-rs/target)
#   ./build.sh cargo build --target aarch64-unknown-linux-gnu --release
#
# Debian packages are built by ./build-deb.sh (this image carries the same
# dpkg-dev/debhelper toolchain it runs there).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="${SRC:-$(cd "$HERE/.." && pwd)}"
IMAGE="xvcd-rs-build:latest"

docker build -t "$IMAGE" "$HERE" > /tmp/xvcd-rs-imagedocker-build.log 2>&1 \
  || { tail -n 30 /tmp/xvcd-rs-imagedocker-build.log; exit 1; }
echo "image ok ($IMAGE)"

if [ "${1:-}" = "deb" ]; then
  echo "deb packaging moved to $(dirname "$0")/build-deb.sh" >&2
  exec "$(dirname "$0")/build-deb.sh" "${@:2}"
fi

exec docker run --rm \
  -v "$SRC":/src \
  -v xvcd-rs-cargo-registry:/usr/local/cargo/registry \
  -v xvcd-rs-cargo-git:/usr/local/cargo/git \
  -w /src/xvcd-rs \
  "$IMAGE" "$@"
