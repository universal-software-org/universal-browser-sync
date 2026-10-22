# Build context: repository root.
#   docker build -f deploy/Dockerfile -t ubs-server .
FROM rust:1.99-slim AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p ubs-server

# TLS is rustls, so the image needs only libc/libgcc.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/ubs-server /usr/local/bin/ubs-server
EXPOSE 8080
ENTRYPOINT ["ubs-server"]
CMD ["serve"]
