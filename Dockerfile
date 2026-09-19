FROM rust:1.95-bookworm AS builder
WORKDIR /app
COPY . .
RUN cargo build --locked --release --features server --bin atrium-server

FROM debian:bookworm-slim
LABEL org.opencontainers.image.title="Atrium" \
      org.opencontainers.image.description="Native Rust SQLite comment backend for Railway" \
      org.opencontainers.image.authors="jihuayu" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/jihuayu/atrium"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/atrium-server /usr/local/bin/
COPY --from=builder /app/LICENSE /licenses/LICENSE
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 CMD curl -fsS "http://127.0.0.1:${PORT:-3000}/health" || exit 1
CMD ["atrium-server"]
