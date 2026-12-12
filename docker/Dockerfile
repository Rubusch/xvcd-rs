# Build environment for xvcd-rs (https://github.com/Rubusch/xvcd-rs).
# edition 2024 => rustc >= 1.85. Host: amd64. Default artifact:
# aarch64-unknown-linux-gnu (the JTAG hosts are ARM64 Linux boards such as
# Raspberry Pi OS); dpkg-dev + debhelper are included to build the .deb.
FROM docker.io/library/rust:1-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
         gcc-aarch64-linux-gnu \
         binutils-aarch64-linux-gnu \
         libc6-dev-arm64-cross \
         ca-certificates \
         dpkg-dev \
         debhelper \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add aarch64-unknown-linux-gnu

# Repo already ships xvcd-rs/.cargo/config.toml with the cross linker.
WORKDIR /src/xvcd-rs
CMD ["cargo", "build", "--release", "--target", "aarch64-unknown-linux-gnu"]
