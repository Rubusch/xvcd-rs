# Convenience entry points for xvcd-rs.
#
# All logic lives in the shell scripts next to the container definition:
#   docker/build.sh       runs cargo inside the build container
#   docker/build-deb.sh   builds the Debian package in that container
# This Makefile only forwards, so the scripts stay usable standalone (they
# accept SRC= and OUT= overrides) and CI can keep calling cargo directly.
#
#   make            help
#   make build      release build for aarch64 (Raspberry Pi targets)
#   make test       native unit tests (cargo test --release --locked)
#   make deb        .deb for arm64, override with: make deb ARCH=amd64
#   make check      crates.io readiness (cargo publish --dry-run)
#   make clean      remove the crate's target/ directory

ARCH ?= arm64

.PHONY: help build test deb check clean

help:
	@echo "targets: build test deb check clean"
	@echo "  build   release build for aarch64 (Raspberry Pi targets)"
	@echo "  test    native unit tests (cargo test --release --locked)"
	@echo "  deb     Debian package for arm64 (make deb ARCH=amd64)"
	@echo "  check   crates.io readiness (cargo publish --dry-run)"
	@echo "  clean   remove xvcd-rs/target/"

build:
	./docker/build.sh

test:
	./docker/build.sh cargo test --release --locked

deb:
	./docker/build-deb.sh $(ARCH)

check:
	./docker/build.sh cargo publish --dry-run --allow-dirty

# target/ is written by the container (root), so it is removed by the
# container as well.
clean:
	docker run --rm -v "$(CURDIR)/xvcd-rs:/crate" \
		docker.io/library/debian:bookworm-slim rm -rf /crate/target
