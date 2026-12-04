# syntax=docker/dockerfile:1
# Build from the repository root (the page uses ../../clients/rust and the
# server's htmx build):  docker build -f examples/rust-landing/Dockerfile .
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY clients/rust/Cargo.toml clients/rust/Cargo.lock clients/rust/
COPY clients/rust/src clients/rust/src
COPY server/assets/htmx-4.0.2.min.js server/assets/
COPY examples/rust-landing/Cargo.toml examples/rust-landing/Cargo.lock examples/rust-landing/
COPY examples/rust-landing/src examples/rust-landing/src
WORKDIR /src/examples/rust-landing
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/examples/rust-landing/target \
    cargo build --release --locked --bin variant-landing \
    && cp target/release/variant-landing /usr/local/bin/variant-landing

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 landing
COPY --from=build /usr/local/bin/variant-landing /usr/local/bin/variant-landing
USER landing
ENV LANDING_BIND=0.0.0.0:3001
EXPOSE 3001
ENTRYPOINT ["variant-landing"]
