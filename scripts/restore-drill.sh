#!/usr/bin/env bash
# leftspin restore drill — restore the newest dump into a scratch database and assert
# the ledger survived.
#
# This drill is the ONLY evidence that the backup exists. A dump file on disk proves
# nothing; a database restored from it, with the audit chain intact, is the evidence.
# Run it after every change to scripts/backup.sh, BACKUP_DIR, the dump format, the
# Postgres image, or the volume layout — and before the first paying customer.
#
# Usage:
#   scripts/restore-drill.sh
#   BACKUP_DIR=/var/backups/leftspin DATABASE_ADMIN_URL=postgres://... scripts/restore-drill.sh
#
# Env:
#   DATABASE_ADMIN_URL   superuser connection string (falls back to DATABASE_URL). Required.
#   BACKUP_DIR           where to find leftspin-*.dump        (default: .data/backups)
#
# The scratch database is <db>_drill_<pid>. It needs CREATE DATABASE privileges, so it
# runs against the same server as the admin URL — never against a production database.
# It is dropped on exit, success or failure (trap EXIT).
set -euo pipefail

die() { printf 'restore-drill: FAILED: %s\n' "$*" >&2; exit 1; }
step() { printf 'restore-drill: %s\n' "$*" >&2; }

ADMIN="${DATABASE_ADMIN_URL:-${DATABASE_URL:-}}"
[ -n "$ADMIN" ] || die "DATABASE_ADMIN_URL (or DATABASE_URL) is not set"
BACKUP_DIR="${BACKUP_DIR:-.data/backups}"

PG_RESTORE="${PG_RESTORE:-pg_restore}"
for bin in psql createdb dropdb; do
  command -v "$bin" >/dev/null 2>&1 || die "$bin not found (install postgresql-client, or run this inside the container)"
done
command -v "$PG_RESTORE" >/dev/null 2>&1 || die "$PG_RESTORE not found (install postgresql-client)"

# pg_restore must be at least the server's major version; Homebrew keeps old clients on
# PATH, so prefer a matching binary when one exists.
if server_num="$(psql "$ADMIN" -tAc 'show server_version_num' 2>/dev/null)" && [ -n "$server_num" ]; then
  server_major=$((server_num / 10000))
  client_major="$("$PG_RESTORE" --version | awk '{print $3}' | cut -d. -f1)"
  if [ "${client_major:-0}" -lt "$server_major" ]; then
    found=""
    for candidate in \
      "/opt/homebrew/opt/postgresql@$server_major/bin/pg_restore" \
      "/usr/lib/postgresql/$server_major/bin/pg_restore" \
      "/usr/local/opt/postgresql@$server_major/bin/pg_restore"; do
      if [ -x "$candidate" ]; then
        PG_RESTORE="$candidate"
        found="1"
        step "server is $server_major.x, client was $client_major.x — using $candidate"
        break
      fi
    done
    [ -n "$found" ] || \
      die "pg_restore is $client_major.x but the server is $server_major.x; install postgresql-client-$server_major or set PG_RESTORE=..."
  fi
fi

[ -d "$BACKUP_DIR" ] || die "BACKUP_DIR '$BACKUP_DIR' does not exist — run scripts/backup.sh first"

# ── the newest dump (names carry a sortable UTC timestamp) ───────────────────
DUMP="$(
  find "$BACKUP_DIR" -maxdepth 1 -type f -name 'leftspin-*.dump' -print | LC_ALL=C sort | tail -n 1
)"
[ -n "$DUMP" ] || die "no leftspin-*.dump in '$BACKUP_DIR' — the backup path has never produced a dump"

# ── scratch database name, derived from the target database ──────────────────
BASE_URL="${ADMIN%%\?*}"
DB_NAME="${BASE_URL##*/}"
case "$DB_NAME" in
  ''|*/*|*[!A-Za-z0-9_.-]*) die "cannot read a database name out of the connection string (path '$DB_NAME'); use postgres://user:pass@host:5432/<db>" ;;
esac
SCRATCH="${DB_NAME}_drill_$$"

# rewrite the URL's database component, keeping user/host/port/params
scratch_url() {
  local url="$1" db="$2" base query=""
  base="${url%%\?*}"
  [ "$url" = "$base" ] || query="?${url#*\?}"
  printf '%s/%s%s' "${base%/*}" "$db" "$query"
}

cleanup() {
  local code=$?
  if [ -n "${SCRATCH:-}" ]; then
    if dropdb --maintenance-db="$ADMIN" --force "$SCRATCH" >/dev/null 2>&1; then
      step "dropped scratch database $SCRATCH"
    elif psql "$ADMIN" -q -v ON_ERROR_STOP=1 -c "drop database if exists \"$SCRATCH\" with (force)" >/dev/null 2>&1; then
      step "dropped scratch database $SCRATCH"
    else
      printf 'restore-drill: warning: could not drop scratch database %s — drop it by hand\n' "$SCRATCH" >&2
    fi
  fi
  exit "$code"
}
trap cleanup EXIT

step "newest dump: $DUMP ($(wc -c < "$DUMP" | tr -d ' ') bytes)"

# ── create the scratch database ─────────────────────────────────────────────
createdb_err=""
if ! createdb_err="$(createdb --maintenance-db="$ADMIN" "$SCRATCH" 2>&1)"; then
  # older client libraries have no --maintenance-db; the URL form works everywhere
  if ! psql "$ADMIN" -q -v ON_ERROR_STOP=1 -c "create database \"$SCRATCH\"" >/dev/null; then
    die "could not create scratch database $SCRATCH: $createdb_err"
  fi
fi
step "created scratch database $SCRATCH"

SCRATCH_URL="$(scratch_url "$ADMIN" "$SCRATCH")"

# `--exit-on-error`: a restore that silently skips half its objects is the bug this
# drill exists to catch. --no-owner/--no-privileges: the scratch server has no roles
# from the source box, and ownership is not what is being tested.
step "restoring (this is the whole point of the exercise)"
"$PG_RESTORE" --no-owner --no-privileges --exit-on-error -d "$SCRATCH_URL" "$DUMP" \
  || die "pg_restore did not complete — the dump in '$DUMP' is not restorable"

# ── assertions ──────────────────────────────────────────────────────────────
q() { psql "$SCRATCH_URL" -tAq -v ON_ERROR_STOP=1 -c "$1"; }

found="$(q "select count(*) from information_schema.tables
            where table_schema = 'public' and table_name in ('runs','ledger','usage_records')")" \
  || die "could not inspect the restored schema"
[ "$found" = "3" ] || die "expected the tables runs, ledger and usage_records; only $found of 3 exist"
step "tables present: runs, ledger, usage_records"

rows="$(q "select count(*) from ledger")" || die "select count(*) from ledger failed on the restored database"
case "$rows" in
  ''|*[!0-9]*) die "select count(*) from ledger returned '$rows', not a number" ;;
esac
step "ledger rows: $rows"

head="$(q "select hash from ledger order by id desc limit 1")" \
  || die "could not read the newest ledger hash"
if [ -z "$head" ]; then
  die "the ledger hash chain head is empty (newest row has no hash) — the audit trail did not survive"
fi
step "ledger chain head: ${head:0:16}…"

printf 'RESTORE DRILL PASSED\n'
