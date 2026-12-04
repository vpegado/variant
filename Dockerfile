# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY server/Cargo.toml server/Cargo.lock ./
COPY server/src ./src
COPY server/migrations ./migrations
COPY server/assets ./assets
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/variant /usr/local/bin/variant

FROM debian:bookworm-slim
# CA certificates: the server makes HTTPS requests (Cloudflare Access keys).
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 --home /data variant && mkdir -p /data && chown variant /data
COPY --from=build /usr/local/bin/variant /usr/local/bin/variant
USER variant
WORKDIR /data
ENV VARIANT_DATABASE_URL=sqlite:///data/variant.db \
    VARIANT_BIND=0.0.0.0:8080 \
    RUST_LOG=info
EXPOSE 8080
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=3s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET /healthz HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q ok <&3"]
ENTRYPOINT ["variant"]
CMD ["serve"]
