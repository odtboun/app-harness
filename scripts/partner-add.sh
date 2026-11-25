#!/usr/bin/env bash
# Mint a partner deployment and print the bundle they need. Idempotent: re-running for the
# same slug never creates a second app.
#
#   ADMIN_KEY=adm_… scripts/partner-add.sh ops@studio.com luma-studio
#   HARNESS_API=https://api.example.com PRESET=trial ADMIN_KEY=… scripts/partner-add.sh …
#
# Env:
#   HARNESS_API   deployment base url           (default http://localhost:8080)
#   ADMIN_KEY     bootstrap admin key           (required)
#   PRESET        trial | pilot | production    (default pilot)
#   APP_NAME      display name                  (default: the slug, title-cased-ish)
#
# Prints: ids, keys, a curl for the OpenAI shim, an SDK snippet, the trace url, and the
# exact deletion command. The secret key is shown once — the API stores only its hash.
set -euo pipefail

SLUG="${2:-}"
EMAIL="${1:-}"
if [[ -z "$SLUG" || -z "$EMAIL" ]]; then
  echo "usage: scripts/partner-add.sh <email> <app-slug>" >&2
  exit 2
fi
if [[ ! "$SLUG" =~ ^[a-z0-9][a-z0-9-]{1,40}$ ]]; then
  echo "app-slug must be lowercase letters, digits and dashes (2-41 chars)" >&2
  exit 2
fi

API="${HARNESS_API:-http://localhost:8080}"
ADMIN_KEY="${ADMIN_KEY:-}"
[[ -n "$ADMIN_KEY" ]] || { echo "ADMIN_KEY is required" >&2; exit 2; }
command -v curl >/dev/null || { echo "curl is required" >&2; exit 2; }
command -v jq >/dev/null || { echo "jq is required (brew install jq / apt-get install jq)" >&2; exit 2; }

case "${PRESET:-pilot}" in
  trial)      MICROS=500000;   DAILY=20;   CONCURRENT=2 ;;
  pilot)      MICROS=50000000; DAILY=200;  CONCURRENT=4 ;;
  production) MICROS=500000000; DAILY=1000; CONCURRENT=8 ;;
  *) echo "PRESET must be trial, pilot or production" >&2; exit 2 ;;
esac
NAME="${APP_NAME:-$SLUG}"

api() { curl -sS -H "x-admin-key: $ADMIN_KEY" -H "content-type: application/json" "$@"; }

existing_id="$(api "$API/v1/admin/apps" | jq -r --arg slug "$SLUG" '.apps[]? | select(.slug == $slug) | .id' | head -n1)"

if [[ -n "$existing_id" ]]; then
  app="$(api "$API/v1/admin/apps/$existing_id")"
  APP_ID="$existing_id"
  PK="$(echo "$app" | jq -r '.publishable_key')"
  SK=""
  RERUN=1
else
  payload="$(jq -n --arg name "$NAME" --arg slug "$SLUG" --arg email "$EMAIL" \
    --argjson micros "$MICROS" --argjson daily "$DAILY" --argjson concurrent "$CONCURRENT" \
    '{name: $name, slug: $slug, config: {
        limits: {monthly_credits_micros: $micros, runs_per_day_per_user: $daily, max_concurrent_runs: $concurrent},
        partner: {email: $email}
      }}')"
  created="$(api -X POST "$API/v1/admin/apps" -d "$payload")"
  if [[ "$(echo "$created" | jq -r '.id // empty')" == "" ]]; then
    echo "create failed: $created" >&2
    exit 1
  fi
  APP_ID="$(echo "$created" | jq -r '.id')"
  PK="$(echo "$created" | jq -r '.publishable_key')"
  SK="$(echo "$created" | jq -r '.secret_key')"
  RERUN=0
fi

TRACE_URL="$API/v1/admin/apps/$APP_ID/runs"

cat <<BUNDLE
──────────────────────────────────────────────────────────────────────
 leftspin — $NAME ($SLUG)
──────────────────────────────────────────────────────────────────────
 app id      $APP_ID
 publishable $PK      ← goes in the app (or the SDK's init)
 secret      ${SK:-<not shown again — rotate with POST /v1/admin/apps/$APP_ID/rotate-keys>}
 trace       $TRACE_URL   (x-secret-key: \$LEFTSPIN_SECRET_KEY)
 preset      ${PRESET:-pilot}: \$$(awk "BEGIN{printf \"%.2f\", $MICROS/1000000}") / month · $DAILY runs/day/user · $CONCURRENT concurrent runs
$([[ "$RERUN" == "1" ]] && echo " note        app already existed — nothing was created and no key was rotated")

1) No SDK, just HTTP (server-side only — this key must never ship in an app):

   curl -s $API/v1/chat/completions \\
     -H "Authorization: Bearer \$LEFTSPIN_SECRET_KEY" \\
     -H "content-type: application/json" \\
     -d '{"model":"anthropic/claude-3.5-haiku","stream":true,
          "messages":[{"role":"user","content":"hello"}]}'

2) With the App SDK (leftspin-sdk):

   import { LeftspinClient } from "leftspin-sdk";
   const client = new LeftspinClient({
     baseUrl: "$API",
     appKey: "$PK",
   });
   await client.signIn(externalUserId: yourUserId);
   for await (const event of client.chat("hello")) process.stdout.write(event.delta ?? "");

3) What ran, and what it cost:

   curl -s "$TRACE_URL" -H "x-secret-key: \$LEFTSPIN_SECRET_KEY" | jq '.runs[0]'

4) Delete this deployment (irreversible; the slug is the confirmation):

   curl -X DELETE "$API/v1/admin/apps/$APP_ID?confirm=$SLUG" \\
     -H "x-admin-key: \$ADMIN_KEY"
──────────────────────────────────────────────────────────────────────
BUNDLE
