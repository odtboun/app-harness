# Production-shaped image: static Rust binary on a slim base.
FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/agentos/Cargo.toml crates/agentos/Cargo.toml
COPY crates/agentos/migrations crates/agentos/migrations
COPY crates/agentos/src crates/agentos/src
RUN cargo build --release --bin agentos

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /src/target/release/agentos /usr/local/bin/agentos
ENV RUST_LOG=agentos=info,sqlx=warn
EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s \
  CMD curl -fsS http://127.0.0.1:8080/v1/health || exit 1
CMD ["agentos", "serve"]
