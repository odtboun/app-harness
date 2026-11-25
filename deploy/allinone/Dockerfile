# All-in-one image: Postgres 16 + API + worker in one container, one port.
#
#   docker build -f deploy/allinone/Dockerfile -t app-harness:allinone .
#   docker run -p 8080:8080 -v leftspin-data:/data app-harness:allinone
#
# Secrets are generated on first boot and kept in /data, so a container restart does
# not invalidate sessions. To pin them, pass JWT_SECRET / ADMIN_KEY /
# ARTIFACT_SIGNING_SECRET / POSTGRES_PASSWORD / APP_DB_PASSWORD as env vars.
#
# Base is the official Postgres image so the database major version matches the
# sandbox (16) and `initdb`/`pg_ctl` are the ones upstream tests; we replace its
# entrypoint with ours, which starts the database and then execs the API.

FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/harness/Cargo.toml crates/harness/Cargo.toml
COPY crates/harness/migrations crates/harness/migrations
COPY crates/harness/src crates/harness/src
# askama compiles the templates into the binary, so they must be in the build context
COPY crates/harness/templates crates/harness/templates
RUN cargo build --release --bin harness

FROM postgres:16-bookworm

RUN apt-get update \
 && apt-get install -y --no-install-recommends curl tini ca-certificates \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/harness /app/harness
# On PATH so `docker compose exec leftspin harness secrets rotate` is the command the
# docs show; without this the binary is only reachable as /app/harness.
RUN ln -sf /app/harness /usr/local/bin/harness
COPY deploy/allinone/entrypoint.sh /app/entrypoint.sh
RUN chmod +x /app/entrypoint.sh && mkdir -p /data && chown postgres:postgres /data

ENV BIND_ADDR=0.0.0.0:8080 \
    HARNESS_DATA_DIR=/data \
    PGDATA=/data/pg \
    LLM_PROVIDER=mock \
    MEDIA_PROVIDER=mock \
    LLM_CACHE=exact

EXPOSE 8080
VOLUME ["/data"]
HEALTHCHECK --interval=15s --timeout=3s --start-period=60s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8080/v1/health || exit 1

ENTRYPOINT ["/usr/bin/tini", "--", "/app/entrypoint.sh"]
