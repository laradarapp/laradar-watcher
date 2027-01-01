# Builds the static Linux binary for the processor that builds, and the image that holds it:
#
#   docker build --target binary --output target/linux .    writes target/linux/laradar-watcher
#   docker build --tag laradar-watcher:0.2.1 .              makes the image

# The same version as in rust-toolchain.toml. That file is not copied, or rustup would download the tools for
# formatting and linting that it lists. The digest is that of the image for all processors, and decides which one is
# used: `docker buildx imagetools inspect rust:<tag>` shows it for a new version.
ARG RUST_IMAGE=rust:1.101.0-alpine3.25@sha256:8d4d01b8a90fa378730b35ca7a07c6dae02c95a3b4ca5e4905807206f26ae997

# The host target of this image is musl, for which Rust links statically. The image brings the C compiler that the TLS
# library needs.
FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked --package laradar-watcher

FROM scratch AS binary
COPY --from=build /src/target/release/laradar-watcher /laradar-watcher

# Nothing else is needed: the certificates of public authorities are in the binary.
FROM scratch
COPY LICENSE /LICENSE
COPY --from=binary /laradar-watcher /laradar-watcher
# Not root. The user has to match the app that shares the spool: see "In a container" in the README.
USER 65532:65532
ENTRYPOINT ["/laradar-watcher"]
