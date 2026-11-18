#!/usr/bin/env bash
# Bootstrap a fresh VPS: Docker, TLS-terminating Caddy, and the leftspin container.
#
#   ./bootstrap.sh api.example.com [--email you@example.com]
#
# Run it from the deploy/vps directory on the host. Point the DNS A record at the
# host first: Caddy asks Let's Encrypt for a certificate as soon as it starts.
set -euo pipefail

DOMAIN="${1:-}"
EMAIL=""
shift || true
while [[ $# -gt 0 ]]; do
  case "$1" in
    --email) EMAIL="$2"; shift 2 ;;
    *) echo "unknown flag: $1" >&2; exit 1 ;;
  esac
done
[[ -n "$DOMAIN" ]] || { echo "usage: ./bootstrap.sh <domain> [--email you@example.com]" >&2; exit 1; }

if ! command -v docker >/dev/null 2>&1; then
  echo "▸ installing docker"
  curl -fsSL https://get.docker.com | sh
fi
docker compose version >/dev/null 2>&1 || {
  echo "docker compose plugin missing"; exit 1
}

if [[ ! -f .env && -f .env.deploy ]]; then
  echo "▸ using .env.deploy (provider settings shipped by 'leftspin deploy')"
  cp .env.deploy .env
  chmod 600 .env
  # the domain is authoritative on the host, whatever the file said
  sed -i "s|^DOMAIN=.*|DOMAIN=$DOMAIN|" .env
  grep -q "^DOMAIN=" .env || echo "DOMAIN=$DOMAIN" >> .env
fi

if [[ ! -f .env ]]; then
  echo "▸ writing .env"
  rand() { head -c 48 /dev/urandom | base64 | tr -dc 'a-zA-Z0-9' | head -c 40; }
  cat > .env <<EOF
DOMAIN=$DOMAIN
ACME_EMAIL=$EMAIL
# providers: leave mock for a first boot, then set real keys and restart
LLM_PROVIDER=${LLM_PROVIDER:-mock}
MEDIA_PROVIDER=${MEDIA_PROVIDER:-mock}
OPENROUTER_API_KEY=${OPENROUTER_API_KEY:-}
OPENROUTER_BASE_URL=https://openrouter.ai/api/v1
LLM_MODEL=${LLM_MODEL:-anthropic/claude-3.5-haiku}
FAL_KEY=${FAL_KEY:-}
FAL_MODEL=${FAL_MODEL:-fal-ai/flux/schnell}
# the container generates and persists the rest in /data/secrets.env
EOF
  chmod 600 .env
else
  echo "▸ .env exists, leaving it alone"
fi

echo "▸ building (first build compiles Rust: ~10-15 min on 2 vCPU)"
docker compose -f compose.prod.yaml --env-file .env up -d --build

echo "▸ waiting for https://$DOMAIN/v1/health"
for _ in $(seq 1 90); do
  if curl -fsS "https://$DOMAIN/v1/health" >/dev/null 2>&1; then
    curl -s "https://$DOMAIN/v1/health"; echo
    echo
    echo "▸ admin key (goes in ADMIN_KEY for the CLI, never in an app):"
    docker compose -f compose.prod.yaml exec -T leftspin sh -c '. /data/secrets.env; echo "  $ADMIN_KEY"'
    echo
    echo "next:"
    echo "  export LEFTSPIN_API=https://$DOMAIN"
    echo "  export ADMIN_KEY=<the key above>"
    echo "  leftspin apps create --name \"MyApp\" --slug myapp --api \$LEFTSPIN_API"
    exit 0
  fi
  sleep 2
done

echo "health check did not pass; logs:" >&2
docker compose -f compose.prod.yaml logs --tail 80 >&2
exit 1
