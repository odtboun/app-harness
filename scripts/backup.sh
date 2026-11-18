#!/usr/bin/env bash
# leftspin database backup — one custom-format dump, optionally pushed off-box, verified.
#
# Usage:
#   scripts/backup.sh                                   # dump into .data/backups
#   BACKUP_S3_URL=s3://leftspin-backups/db scripts/backup.sh
#   BACKUP_S3_URL=... BACKUP_CLEANUP=1 scripts/backup.sh   # delete local after verified upload
#
# Env:
#   DATABASE_ADMIN_URL   connection string to dump (falls back to DATABASE_URL). Required.
#   BACKUP_DIR           destination directory                (default: .data/backups)
#   BACKUP_KEEP          how many dumps to retain             (default: 14)
#   BACKUP_S3_URL        s3://bucket/prefix upload target     (default: unset = local only)
#   BACKUP_CLEANUP       "1" removes the local file after a *verified* upload
#   PG_DUMP/PG_RESTORE   override the client binaries (see the version note below)
#   AWS_*                normal AWS CLI credentials/profile for the upload
#
# The dump is `pg_dump -Fc`: already compressed (so no gzip) and restorable table by
# table with pg_restore. Every step fails loudly — a backup nobody can prove is
# restorable is worse than a job that exits non-zero. Prove it with
# `scripts/restore-drill.sh` after changing anything here.
set -euo pipefail

MIN_BYTES=10240   # a dump smaller than this never contains a real schema
MIN_ENTRIES=10    # pg_restore -l must list at least this many archive entries

die() { printf 'backup: error: %s\n' "$*" >&2; exit 1; }
note() { printf 'backup: %s\n' "$*" >&2; }

DB_URL="${DATABASE_ADMIN_URL:-${DATABASE_URL:-}}"
[ -n "$DB_URL" ] || die "DATABASE_ADMIN_URL (or DATABASE_URL) is not set"
BACKUP_DIR="${BACKUP_DIR:-.data/backups}"
BACKUP_KEEP="${BACKUP_KEEP:-14}"
case "$BACKUP_KEEP" in ''|*[!0-9]*) die "BACKUP_KEEP must be a positive integer, got '$BACKUP_KEEP'" ;; esac
[ "$BACKUP_KEEP" -ge 1 ] || die "BACKUP_KEEP must be >= 1"

PG_DUMP="${PG_DUMP:-pg_dump}"
PG_RESTORE="${PG_RESTORE:-pg_restore}"
command -v "$PG_DUMP" >/dev/null 2>&1 || die "$PG_DUMP not found. Container: docker exec <c> su postgres -c \"...\" / Debian: apt-get install -y postgresql-client"
command -v "$PG_RESTORE" >/dev/null 2>&1 || die "$PG_RESTORE not found (same package as pg_dump: postgresql-client)"

# A client newer than the server is fine; an older one refuses to dump (and pg_restore
# refuses a newer archive). Homebrew keeps old clients on PATH, so prefer a matching
# binary when one exists and name the fix when none does.
if server_num="$(psql "$DB_URL" -tAc 'show server_version_num' 2>/dev/null)" && [ -n "$server_num" ]; then
  server_major=$((server_num / 10000))
  client_major="$("$PG_DUMP" --version | awk '{print $3}' | cut -d. -f1)"
  if [ "${client_major:-0}" -lt "$server_major" ]; then
    matched=""
    for candidate in \
      "/opt/homebrew/opt/postgresql@$server_major/bin/pg_dump" \
      "/usr/lib/postgresql/$server_major/bin/pg_dump" \
      "/usr/local/opt/postgresql@$server_major/bin/pg_dump"; do
      if [ -x "$candidate" ]; then matched="$candidate"; break; fi
    done
    if [ -n "$matched" ]; then
      PG_DUMP="$matched"
      PG_RESTORE="$(dirname "$matched")/pg_restore"
      note "server is $server_major.x, client was $client_major.x — using $matched"
    else
      die "pg_dump is $client_major.x but the server is $server_major.x (an older client refuses). Install postgresql-client-$server_major or set PG_DUMP=/path/to/pg_dump-$server_major"
    fi
  fi
fi

# An off-box target with no client is a configuration error, not something to discover
# after the dump: a backup that silently stays on the same disk is worse than a failure.
if [ -n "${BACKUP_S3_URL:-}" ] && ! command -v aws >/dev/null 2>&1; then
  printf '%s\n' \
    "backup: error: BACKUP_S3_URL is set but the aws CLI is not installed." \
    "  A dump that silently stays on the same disk is not a backup. Install it, then re-run:" \
    "    macOS:          brew install awscli" \
    "    Debian/Ubuntu:  apt-get install -y awscli" \
    "    install script: curl -sSL https://awscli.amazonaws.com/awscli-exe-linux-\$(uname -m).zip -o awscliv2.zip && unzip -q awscliv2.zip && ./aws/install" \
    "  or unset BACKUP_S3_URL to accept a local-only backup." >&2
  exit 78   # EX_CONFIG
fi

mkdir -p "$BACKUP_DIR"
[ -w "$BACKUP_DIR" ] || die "$BACKUP_DIR is not writable"

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="$BACKUP_DIR/leftspin-$STAMP.dump"
TMP="$OUT.partial"
trap 'rm -f "$TMP"' EXIT

note "dumping to $OUT"
if ! "$PG_DUMP" --no-owner --no-privileges -Fc -f "$TMP" "$DB_URL"; then
  die "pg_dump failed (connection string not printed on purpose)"
fi
mv -f "$TMP" "$OUT"
chmod 600 "$OUT"

bytes="$(wc -c < "$OUT" | tr -d ' ')"
[ "$bytes" -gt "$MIN_BYTES" ] || die "dump is only ${bytes} bytes (expected > $MIN_BYTES) — the dump is empty or truncated"

# `pg_restore -l` is the cheapest proof that the archive is a readable custom dump.
entries="$("$PG_RESTORE" -l "$OUT" | grep -cE '^[0-9]+;' || true)"
[ "$entries" -ge "$MIN_ENTRIES" ] || die "pg_restore -l listed only $entries entries (expected >= $MIN_ENTRIES)"

tables="$("$PG_RESTORE" -l "$OUT" | grep -cE 'TABLE DATA' || true)"

# keep the newest BACKUP_KEEP dumps; names carry a sortable UTC timestamp
prune() {
  local files=() f i count
  while IFS= read -r f; do files+=("$f"); done < <(
    find "$BACKUP_DIR" -maxdepth 1 -type f -name 'leftspin-*.dump' -print | LC_ALL=C sort
  )
  count="${#files[@]}"
  [ "$count" -gt "$BACKUP_KEEP" ] || return 0
  for ((i = 0; i < count - BACKUP_KEEP; i++)); do
    rm -f -- "${files[$i]}"
    note "pruned ${files[$i]}"
  done
}

file_md5() {
  if command -v md5 >/dev/null 2>&1; then md5 -q "$1"
  elif command -v md5sum >/dev/null 2>&1; then md5sum "$1" | awk '{print $1}'
  else return 1
  fi
}

SHOWN="$OUT"
uploaded="no"
if [ -n "${BACKUP_S3_URL:-}" ]; then
  rest="${BACKUP_S3_URL#s3://}"
  bucket="${rest%%/*}"
  case "$rest" in
    */*) prefix="${rest#*/}" ;;
    *)   prefix="" ;;
  esac
  [ -n "$bucket" ] || die "BACKUP_S3_URL must look like s3://bucket/prefix, got '$BACKUP_S3_URL'"
  key="${prefix:+${prefix%/}/}$(basename "$OUT")"

  note "uploading to s3://$bucket/$key"
  aws s3 cp --only-show-errors "$OUT" "s3://$bucket/$key" || die "aws s3 cp failed — local dump kept at $OUT, no cleanup done"
  uploaded="yes"

  verified="no"
  if head="$(aws s3api head-object --bucket "$bucket" --key "$key" --query '[ContentLength,ETag]' --output text 2>/dev/null)"; then
    remote_bytes="$(printf '%s' "$head" | awk '{print $1}')"
    remote_etag="$(printf '%s' "$head" | awk '{print $2}' | tr -d '"')"
    if [ "$remote_bytes" != "$bytes" ]; then
      die "upload verification failed: local $bytes bytes, remote $remote_bytes bytes (s3://$bucket/$key)"
    fi
    if local_md5="$(file_md5 "$OUT" 2>/dev/null)"; then
      # S3 ETag is the MD5 for single-part uploads; multipart ETags end in "-N".
      case "$remote_etag" in
        *-*) note "multipart ETag $remote_etag — size matched, md5 not comparable" ;;
        *)
          [ "$remote_etag" = "$local_md5" ] || die "upload verification failed: md5 $local_md5 local vs $remote_etag remote"
          ;;
      esac
    else
      note "no md5 tool on this host — remote size matched, md5 not compared"
    fi
    verified="yes"
  else
    note "warning: aws s3api head-object unavailable (no permission or old CLI) — upload not verified"
  fi

  if [ "${BACKUP_CLEANUP:-0}" = "1" ]; then
    if [ "$verified" = "yes" ]; then
      rm -f -- "$OUT"
      SHOWN="$OUT (deleted locally)"
      note "BACKUP_CLEANUP=1: removed local copy of $OUT"
    else
      note "warning: BACKUP_CLEANUP=1 but the upload could not be verified — keeping $OUT"
    fi
  fi
fi

prune

human="$(awk -v b="$bytes" 'BEGIN { printf "%.1f KB", b / 1024 }')"
printf 'backup: %s  %s (%s bytes)  %s entries  %s tables  uploaded=%s\n' \
  "$SHOWN" "$human" "$bytes" "$entries" "$tables" "$uploaded"
