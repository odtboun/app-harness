#!/usr/bin/env bash
# Proves the README's agent prompt actually works: init -> app -> run -> tail.
set -euo pipefail
# Works against any deployment: AGENTOS_API + ADMIN_KEY, or the local sandbox.
API="${AGENTOS_API:-http://localhost:8080}"
BIN=./target/debug/harness
if [[ -z "${ADMIN_KEY:-}" && -f .env ]]; then
  ADMIN_KEY="$(grep -E '^ADMIN_KEY=' .env | cut -d= -f2-)"
fi
ADMIN="${ADMIN_KEY:?set ADMIN_KEY or provide one in .env}"

OUT=$("$BIN" init --api "$API" --admin-key "$ADMIN" --name "Agent Test" --slug "agent-test-$RANDOM" --xcconfig /tmp/agent-test.xcconfig)
APP_ID=$(printf '%s\n' "$OUT" | awk '/^app id/{print $3}')
PK=$(printf '%s' "$OUT" | grep -o 'pk_test_[a-f0-9]*' | head -1)
SK=$(printf '%s' "$OUT" | grep -o 'sk_test_[a-f0-9]*' | head -1)
echo "init: app=$APP_ID pk=${PK:0:12}… sk=${SK:0:7}…"
echo "xcconfig: $(grep -c LEFTSPIN /tmp/agent-test.xcconfig) lines"

TOKEN=$(curl -s -X POST "$API/v1/session" -H 'content-type: application/json' \
  -d "{\"app_key\":\"$PK\",\"external_user_id\":\"agent-e2e\"}" \
  | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
RUN=$(curl -s -X POST "$API/v1/runs" -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"workflow":"chat","input":{"message":"hello from the install prompt"}}' \
  | python3 -c 'import sys,json;print(json.load(sys.stdin)["run_id"])')
echo "run: $RUN"

# the prompt tells the agent to prove it with `runs tail`
"$BIN" runs tail "$RUN" --app "$APP_ID" --secret-key "$SK" --api "$API" | tail -3
