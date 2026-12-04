# syntax=docker/dockerfile:1
# The capacity benchmark with its own release server, for running on a host
# that should not need a Rust toolchain. Build from the repository root:
#
#   docker build -f bench/Dockerfile -t variant-bench .
#   docker run --rm --cpus 3 -v variant-bench-data:/bench/bench/data \
#     -v "$PWD/results:/bench/bench/results" variant-bench run --label my-host
#
# The server runs inside the same container on its own databases, so nothing
# touches a production instance on the host.
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY server/Cargo.toml server/Cargo.lock server/
COPY server/src server/src
COPY server/migrations server/migrations
COPY server/assets server/assets
COPY bench/Cargo.toml bench/Cargo.lock bench/
COPY bench/src bench/src
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/server/target \
    --mount=type=cache,target=/src/bench/target \
    cd server && cargo build --release --locked && cp target/release/variant /usr/local/bin/ \
    && cd ../bench && cargo build --release --locked && cp target/release/variant-bench /usr/local/bin/

FROM debian:bookworm-slim
# The HTTP client will not start without the system's CA certificates.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# `run` starts the server at ../server/target/release/variant by default.
COPY --from=build /usr/local/bin/variant /bench/server/target/release/variant
COPY --from=build /usr/local/bin/variant-bench /usr/local/bin/variant-bench
WORKDIR /bench/bench
VOLUME ["/bench/bench/data"]
ENTRYPOINT ["variant-bench"]
CMD ["run", "--label", "docker"]
