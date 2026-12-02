# Local development stack: postgres + api + worker + admin + user (hot reload).
# Requires: Docker, Compose v2, .env (see README).

COMPOSE := ./scripts/docker-dev.sh

.PHONY: dev dev-up dev-down dev-logs dev-status dev-build dev-restart

## Start full dev stack (build dev images on first run; preserves postgres-data volume).
dev dev-up:
	$(COMPOSE) up -d --build

## Stop dev stack (does not remove volumes).
dev-down:
	$(COMPOSE) down

## Follow logs (api, worker, admin, user).
dev-logs:
	$(COMPOSE) logs -f --tail=200 api worker admin user

## Show service status and verify dev images/commands.
dev-status:
	$(COMPOSE) ps
	@./scripts/dev-stack-check.sh

## Rebuild dev tool images only (Rust/Node base with cargo-watch / pnpm install).
dev-build:
	$(COMPOSE) build api worker admin user

## Restart app containers without rebuilding images.
dev-restart:
	$(COMPOSE) restart api worker admin user