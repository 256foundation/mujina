# Build toolchain image for running checks in a reproducible environment.
#
# The Rust compiler and just are pinned to exact versions. The base
# image is pinned by digest. Apt packages come from the Debian
# bookworm repos bundled in the base image; their exact versions can
# drift across builds but are stable system libraries that don't
# affect build output.

FROM docker.io/library/rust:1.100-bookworm@sha256:baa95ea4bfe4278d161bbaedb2c1b45586bd1d7981569d63a268235f5467f311

# These are pinned to the exact toolchain release by the base image digest.
RUN rustup toolchain install 1.100 --component rustfmt --component clippy

RUN apt-get update && apt-get install -y --no-install-recommends \
    libudev-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN cargo install --locked just --version 1.40.0

# Install the cargo tools the recipes use, at the versions
# tools.just names. Only tools.just is copied in, so a recipe
# edit in the justfile does not invalidate this layer.
WORKDIR /setup
COPY tools.just ./
RUN just --justfile tools.just setup-tools

WORKDIR /workspace
