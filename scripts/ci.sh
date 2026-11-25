#!/usr/bin/env bash
# CI entrypoint: same stack as `make dev`, but no Homebrew assumptions.
# Expects Postgres (and optionally an S3 endpoint) to already be reachable via env.
set -euo pipefail
cd "$(dirname "$0")/.."

DATA="$PWD/.data"
mkdir -p "$DATA/pids" "$DATA/logs"
BIN=./target/debug/harness

# Tenant provider keys need a master key; CI generates one per run (the database is ephemeral).
export HARNESS_MASTER_KEY="$(openssl rand -base64 32)"
export HARNESS_MASTER_KEY_VERSION=1

echo "▸ migrate + seed"
$BIN migrate
$BIN seed > "$DATA/seed.json"

echo "▸ signal sink"
node scripts/signal-sink.mjs > "$DATA/logs/sink.log" 2>&1 &
SINK_PID=$!
disown "$SINK_PID" 2>/dev/null || true

echo "▸ api"
$BIN serve > "$DATA/logs/api.log" 2>&1 &
API_PID=$!
disown "$API_PID" 2>/dev/null || true
echo "$API_PID" > "$DATA/pids/api.pid"

for _ in $(seq 1 60); do
  curl -sf -o /dev/null http://127.0.0.1:8080/v1/health && break
  sleep 0.5
done
curl -sf http://127.0.0.1:8080/v1/health > /dev/null || { echo "api did not start"; tail -30 "$DATA/logs/api.log"; exit 1; }

echo "▸ worker (lease 5s, chaos enabled for retry drills)"
SIGNAL_WEBHOOK_URL="http://127.0.0.1:8099/events" \
PUSH_PROVIDER=expo \
EXPO_PUSH_URL="http://127.0.0.1:8099/expo-push" \
ALLOW_CHAOS=true \
LEASE_SECONDS=5 \
WORKER_CONCURRENCY=3 \
  $BIN worker > "$DATA/logs/worker.log" 2>&1 &
WORKER_PID=$!
disown "$WORKER_PID" 2>/dev/null || true
echo "$WORKER_PID" > "$DATA/pids/worker.pid"

cleanup() {
  kill "$API_PID" "$WORKER_PID" "$SINK_PID" 2>/dev/null || true
  pkill -f "target/debug/harness" 2>/dev/null || true
  pkill -f "signal-sink.mjs" 2>/dev/null || true
}
trap cleanup EXIT

# claim_run is global by design, so these tests build their own database.
echo "▸ dispatcher fairness (per-app cap + ordering)"
cargo test --test claim_fairness -- --test-threads=1

echo "▸ acceptance suite (runtime)"
node e2e/acceptance.mjs

echo "▸ workbench suite (control plane)"
node e2e/workbench.mjs

echo "▸ stage-0 additions (schedules, replay, cache, webhooks, config version)"
node e2e/stage0.mjs
node e2e/context.mjs

# The OpenAI shim is only "compatible" if real clients work: install them, then run them.
echo "▸ openai-compatible surface (openai JS + Vercel AI SDK + openai Python)"
npm --prefix e2e/clients install --silent --no-audit --no-fund
node e2e/openai-compat.mjs

# Partner minting is idempotent and its bundle is true (admin key from the suite env)
node e2e/partner.mjs

# The operator UI: auth, the three pages, and what they must contain
node e2e/ui.mjs

# Tenant keys at rest, per-app caps and per-app rate (item 5)
node e2e/byok.mjs
