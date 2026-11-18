#!/usr/bin/env bash
# Restart just the durable worker — handy for the "kill it mid-run" demo.
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:-restart}" in
  stop|kill)
    pkill -9 -f "target/debug/harness worker" 2>/dev/null || true
    rm -f .data/pids/worker.pid
    echo "worker killed"
    ;;
  start|restart)
    pkill -f "target/debug/harness worker" 2>/dev/null || true
    sleep 0.3
    SIGNAL_WEBHOOK_URL="${SIGNAL_WEBHOOK_URL:-http://127.0.0.1:8099/events}" \
      nohup ./target/debug/harness worker > .data/logs/worker.log 2>&1 &
    echo $! > .data/pids/worker.pid
    echo "worker running (pid $!)"
    ;;
  *)
    echo "usage: scripts/worker.sh [start|stop|restart]" >&2
    exit 1
    ;;
esac
