# syntax=docker/dockerfile:1
# Build context: repository root.
#   docker build -f deploy/Dockerfile -t ubs-server .
FROM rust:1.99-slim AS build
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

# TLS is rustls, so the image needs only libc/libgcc.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /ubs-server /usr/local/bin/ubs-server
EXPOSE 8080
# Healthy while the server answers and reaches Postgres; Unraid shows the state.
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/ubs-server", "healthcheck"]
ENTRYPOINT ["ubs-server"]
CMD ["serve"]
