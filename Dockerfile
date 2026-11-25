# Production-shaped image: static Rust binary on a slim base.
FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/harness/Cargo.toml crates/harness/Cargo.toml
COPY crates/harness/migrations crates/harness/migrations
COPY crates/harness/src crates/harness/src
# askama compiles the templates into the binary, so they must be in the build context
COPY crates/harness/templates crates/harness/templates
RUN cargo build --release --bin harness

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /src/target/release/harness /usr/local/bin/harness
ENV RUST_LOG=harness=info,sqlx=warn
EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s \
  CMD curl -fsS http://127.0.0.1:8080/v1/health || exit 1
CMD ["harness", "serve"]
