#!/bin/sh
# One container: Postgres + migrations + API + worker.
#
# This is the shape a $1/month box needs, and it is the same artifact everywhere:
# maritime.sh (--repo … --public --port 8080), a plain VPS, Fly, Railway, or a
# laptop. State lives in /data, so the container can be replaced without data loss.
set -eu

PGDATA="${PGDATA:-/data/pg}"
DB_NAME="${DB_NAME:-leftspin}"
SECRETS=/data/secrets.env

mkdir -p /data /data/artifacts
chown -R postgres:postgres /data

rand() { head -c 48 /dev/urandom | base64 | tr -dc 'a-zA-Z0-9' | head -c 40; }

# Secrets are generated once and kept on the volume: a restart must not invalidate
# every session token, and the database role password must survive too.
if [ ! -s "$SECRETS" ]; then
  {
    echo "JWT_SECRET=${JWT_SECRET:-$(rand)}"
    echo "ADMIN_KEY=${ADMIN_KEY:-$(rand)}"
    echo "ARTIFACT_SIGNING_SECRET=${ARTIFACT_SIGNING_SECRET:-$(rand)}"
    echo "POSTGRES_PASSWORD=${POSTGRES_PASSWORD:-$(rand)}"
    echo "APP_DB_PASSWORD=${APP_DB_PASSWORD:-$(rand)}"
  } > "$SECRETS"
  chmod 600 "$SECRETS"
  echo "[leftspin] generated secrets in $SECRETS"
fi
# shellcheck disable=SC1090
. "$SECRETS"
export JWT_SECRET ADMIN_KEY ARTIFACT_SIGNING_SECRET POSTGRES_PASSWORD APP_DB_PASSWORD

if [ ! -s "$PGDATA/PG_VERSION" ]; then
  echo "[leftspin] initialising postgres in $PGDATA"
  su postgres -c "initdb -D $PGDATA --auth-local=trust --auth-host=scram-sha-256 -E UTF8" >/dev/null
  {
    echo "host all all 127.0.0.1/32 scram-sha-256"
    echo "host all all ::1/128 scram-sha-256"
  } >> "$PGDATA/pg_hba.conf"
  cat >> "$PGDATA/postgresql.conf" <<'CONF'
listen_addresses = '127.0.0.1'
shared_buffers = 128MB
max_connections = 60
CONF
fi

echo "[leftspin] starting postgres"
if ! su postgres -c "pg_ctl -D $PGDATA -l /data/pg.log -w start"; then
  echo "[leftspin] postgres failed to start:"; tail -20 /data/pg.log; exit 1
fi

su postgres -c "psql -tAc \"select 1 from pg_database where datname='$DB_NAME'\"" | grep -q 1 \
  || su postgres -c "createdb $DB_NAME"
su postgres -c "psql -q -c \"alter user postgres with password '$POSTGRES_PASSWORD'\""

DATABASE_URL="postgres://harness_app:${APP_DB_PASSWORD}@127.0.0.1:5432/${DB_NAME}"
DATABASE_ADMIN_URL="postgres://postgres:${POSTGRES_PASSWORD}@127.0.0.1:5432/${DB_NAME}"
export DATABASE_URL DATABASE_ADMIN_URL
export HARNESS_DATA_DIR="${HARNESS_DATA_DIR:-/data}"

# A public URL is required for absolute stream/artifact URLs. Without one we run in
# dev mode so `docker run -p 8080:8080` works immediately; a deployed box must set it.
if [ -n "${PUBLIC_BASE_URL:-}" ]; then
  export APP_ENV="${APP_ENV:-production}"
else
  export PUBLIC_BASE_URL="http://127.0.0.1:8080"
  export APP_ENV="${APP_ENV:-dev}"
  echo "[leftspin] PUBLIC_BASE_URL not set — running in dev mode (set it for a public deployment)"
fi

echo "[leftspin] migrating (APP_ENV=$APP_ENV)"
/app/harness migrate

if [ "${LEFTSPIN_SEED_DEMO:-0}" = "1" ]; then
  echo "[leftspin] seeding demo apps"
  /app/harness seed || true
fi

echo "[leftspin] serving on ${BIND_ADDR:-0.0.0.0:8080} (worker embedded)"
exec /app/harness serve --with-worker
