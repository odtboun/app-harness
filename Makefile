.PHONY: link-cli help setup dev stop seed migrate build test-swift e2e e2e-agent e2e-workbench e2e-stage0 e2e-docker smoke doctor clean-reset ios android up down logs keys docker-keys backup drill

help:
	@echo "first run:   make setup && make dev"
	@echo ""
	@echo "make setup    install node deps + build the SDK and the Rust binaries"
	@echo "make dev      boot the native sandbox (postgres, minio, api, worker, sink)"
	@echo "make stop     stop api + worker + sink"
	@echo "make e2e      18 suites · 392 checks (kill/restart, retry, stream reconnect, isolation, BYOK, agents, lifecycle)"
	@echo "make e2e-workbench  16 control-plane checks (apps, keys, audit, rotation, CLI)"
	@echo "make ios      open the demo app in the iOS simulator (Android: make android)"
	@echo "make doctor   check local wiring"
	@echo "make seed     re-seed demo apps and rewrite client keys"
	@echo "make reset    drop demo app data and re-seed"
	@echo ""
	@echo "docker path (optional, prod-shaped):"
	@echo "make up       docker compose up -d --build (api+worker+postgres+floci+sink)"
	@echo "make down     docker compose down"
	@echo "make logs     follow api + worker logs"
	@echo "make e2e-docker  container-path smoke: kill worker container, resume, signals"
	@echo "make keys     point the Expo app at the containerised sandbox"
	@echo ""
	@echo "requires: rust, node 22, postgres 16, minio+mc (or docker+colima), xcode for iOS"

setup:
	@npm --prefix packages/client-ts install --no-audit --no-fund
	@npm --prefix apps/demo-mobile install --no-audit --no-fund
	@npm --prefix packages/client-ts run build
	@cargo build
	@echo "setup done"

dev:
	@bash scripts/dev.sh

stop:
	@bash scripts/stop.sh

build:
	@cargo build
	@npm --prefix packages/client-ts run build

migrate:
	@./target/debug/harness migrate

seed:
	@./target/debug/harness seed >/dev/null && echo "seeded (.data/demo-apps.json)"

conformance:
	@node e2e/conformance.mjs

# Every suite, one aggregate. The runner loads .env itself (so this works from a clean shell,
# which the plain node lines did not — partner.mjs needs ADMIN_KEY), refuses to start without a
# service on :8080, and keeps going after a failure instead of hiding every later suite behind it.
e2e:
	@node scripts/run-suites.mjs

# ── checks that CI runs, so they can run before a push ───────────────────────
lint:
	@rustup update stable --no-self-update >/dev/null 2>&1 || true
	@cargo fmt --all -- --check
	@cargo clippy --all-targets -- -D warnings
	@npm --prefix packages/client-ts run build
	@echo "fmt + clippy + types ok ($(shell rustc --version | cut -d' ' -f2))"

# ── deployment ───────────────────────────────────────────────────────────────
deploy-image:
	@docker build -f deploy/allinone/Dockerfile -t app-harness:allinone .

deploy-local: deploy-image
	@docker rm -f leftspin-test >/dev/null 2>&1 || true
	@docker run -d --name leftspin-test -p 8090:8080 -v leftspin-test-data:/data \
		-e LEFTSPIN_SEED_DEMO=1 app-harness:allinone >/dev/null
	@printf "waiting for health"; for i in $$(seq 1 90); do \
		curl -fsS localhost:8090/v1/health >/dev/null 2>&1 && break; printf "."; sleep 1; done; echo
	@curl -s localhost:8090/v1/health; echo
	@echo "logs: docker logs -f leftspin-test   (app keys are printed by the seed)"

test-swift:
	@cd packages/client-swift && swift test
	@echo "(live: HARNESS_APP_KEY=pk_… swift test --filter LiveTests)"

e2e-workbench:
	@node e2e/workbench.mjs

e2e-stage0:
	@node e2e/stage0.mjs

# the hosted agent loop: durable runs, self-hostable, keys off the device
e2e-agent:
	@node e2e/agent.mjs

e2e-context:
	@node e2e/context.mjs

# the OpenAI-compatible surface, with three real clients (item 1)
e2e-openai:
	@npm --prefix e2e/clients install --silent --no-audit --no-fund
	@node e2e/openai-compat.mjs

# partner minting: idempotent, and the bundle's commands work (item 2)
e2e-partner:
	@node e2e/partner.mjs

# plan ceilings: runs_per_month, storage_bytes, artifact delete, limits guard, operator read
e2e-cloud:
	@node e2e/cloud.mjs

# BYOK with the real provider shape: spurious harness with LLM_PROVIDER=openrouter, no deployment key
e2e-byok-live:
	@node e2e/byok_live.mjs

# BYOK media with the real provider shape: spurious harness with MEDIA_PROVIDER=fal, no deployment key
e2e-media-live:
	@node e2e/media_live.mjs

# OpenAI-compatible provider routing: default OpenRouter preset, Fal relay preset, LLM_EXTRA_PROVIDERS
e2e-fal-text-live:
	@node e2e/fal_text_live.mjs

# operator lifecycle: disable/enable, artifact prune, erase app + blobs
e2e-lifecycle:
	@node e2e/lifecycle.mjs

# the server-rendered operator UI (item 3)
e2e-ui:
	@node e2e/ui.mjs

# tenant provider keys, app caps and app rate (item 5; needs HARNESS_MASTER_KEY)
e2e-byok:
	@node e2e/byok.mjs

# Against a deployed URL, not localhost: HARNESS_API=https://… ADMIN_KEY=… make smoke
smoke:
	@test -n "$$HARNESS_API" || (echo "HARNESS_API is required (the deployment base URL)" && exit 1)
	@node e2e/smoke.mjs

backup:
	@./scripts/backup.sh

drill:
	@./scripts/restore-drill.sh

e2e-docker:
	@npm --prefix packages/client-ts run build
	@node e2e/docker-smoke.mjs

link-cli:
	@mkdir -p $$HOME/.local/bin
	@ln -sf "$(CURDIR)/scripts/harness" $$HOME/.local/bin/harness
	@echo "harness -> $(CURDIR)/scripts/harness (add ~/.local/bin to PATH if needed)"

doctor:
	@./target/debug/harness doctor

ios:
	@npm --prefix packages/client-ts run build
	@cd apps/demo-mobile && npm run ios

android:
	@npm --prefix packages/client-ts run build
	@cd apps/demo-mobile && npm run android

clean-reset:
	@./target/debug/harness seed --reset >/dev/null && echo "demo apps reset"

up:
	@# docker path needs a daemon; colima is the one installed here (no Docker Desktop)
	@docker info >/dev/null 2>&1 || (echo "starting colima…" && colima start --vm-type vz --cpu 4 --memory 6)
	@docker compose up -d --build
	@echo "waiting for api…"
	@for i in $$(seq 1 60); do curl -sf -o /dev/null http://localhost:8080/v1/health && break; sleep 2; done
	@curl -s http://localhost:8080/v1/health | python3 -m json.tool
	@echo "keys: make keys"

down:
	@docker compose down

logs:
	@docker compose logs -f api worker

keys docker-keys:
	@docker compose exec -T api cat /app/.data/demo-apps.json > .data/demo-apps-docker.json
	@node scripts/write-client-env.mjs .data/demo-apps-docker.json http://localhost:8080
