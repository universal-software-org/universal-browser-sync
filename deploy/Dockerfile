# syntax=docker/dockerfile:1
# Build context: repository root.
#   docker build -f deploy/Dockerfile -t ubs-server .
# Same Debian release as the runtime image below: the binary needs the glibc it was built against.
FROM rust:1.99-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# Cache mounts keep the downloaded crates and compiled dependencies between
# builds, so a rebuild after a source change recompiles only what changed.
# Thin LTO with parallel codegen builds several times faster than the
# workspace's full LTO, for a binary that is a little less optimized.
ENV CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ubs-server \
    && cp target/release/ubs-server /ubs-server
# The data directory, owned by the image's user. A named volume starts out
# with this ownership; a bind mount keeps its host owner (see docs/self-hosting.md).
RUN mkdir /data

# SQLite is compiled in, so the image needs only libc/libgcc.
FROM gcr.io/distroless/cc-debian13:nonroot
LABEL org.opencontainers.image.source=https://github.com/universal-software-org/universal-browser-sync \
      org.opencontainers.image.description="Universal Browser Sync server" \
      org.opencontainers.image.licenses=AGPL-3.0-or-later \
      net.unraid.docker.icon=https://raw.githubusercontent.com/universal-software-org/universal-browser-sync/master/extension/public/icon/128.png
COPY --from=build /ubs-server /usr/local/bin/ubs-server
COPY --from=build --chown=nonroot:nonroot /data /data
ENV UBS_DATABASE=/data/ubs.db UBS_BACKUP_DIR=/data/backups
VOLUME /data
EXPOSE 8080
# Healthy while the server answers and can read its database; Unraid shows the state.
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/ubs-server", "healthcheck"]
ENTRYPOINT ["ubs-server"]
CMD ["serve"]
