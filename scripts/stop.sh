#!/usr/bin/env bash
# Stop the sandbox services (leaves Postgres and MinIO data intact).
set -uo pipefail
cd "$(dirname "$0")/.."
for name in api worker sink; do
  pidfile=".data/pids/$name.pid"
  if [ -f "$pidfile" ] && kill -0 "$(cat "$pidfile")" 2>/dev/null; then
    kill "$(cat "$pidfile")" 2>/dev/null
    echo "stopped $name"
  fi
  rm -f "$pidfile"
done
pkill -f "target/debug/agentos worker" 2>/dev/null || true
pkill -f "target/debug/agentos serve" 2>/dev/null || true
exit 0
