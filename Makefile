.PHONY: help dev stop seed migrate build e2e doctor clean-reset ios android

help:
	@echo "make dev      boot the whole local sandbox (postgres, s3, api, worker)"
	@echo "make stop     stop api + worker + sink"
	@echo "make e2e      run the acceptance suite (needs 'make dev' once)"
	@echo "make ios      build the SDK + open the demo app in the iOS simulator"
	@echo "make doctor   check local wiring"
	@echo "make seed     re-seed demo apps and rewrite client keys"
	@echo "make reset    drop demo app data and re-seed"

dev:
	@bash scripts/dev.sh

stop:
	@bash scripts/stop.sh

build:
	@cargo build
	@npm --prefix packages/sdk run build

migrate:
	@./target/debug/agentos migrate

seed:
	@./target/debug/agentos seed >/dev/null && echo "seeded (.data/demo-apps.json)"

e2e:
	@npm --prefix packages/sdk run build
	@node e2e/acceptance.mjs

doctor:
	@./target/debug/agentos doctor

ios:
	@npm --prefix packages/sdk run build
	@cd apps/demo-mobile && npm run ios

android:
	@npm --prefix packages/sdk run build
	@cd apps/demo-mobile && npm run android

clean-reset:
	@./target/debug/agentos seed --reset >/dev/null && echo "demo apps reset"
