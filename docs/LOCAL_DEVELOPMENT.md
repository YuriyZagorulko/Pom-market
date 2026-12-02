# Local development (Docker)

## Quick start

```bash
cp .env.example .env
./scripts/generate-secrets.sh   # paste into .env
make dev
make dev-status
```

| URL | Service |
|-----|---------|
| http://localhost:4322 | Admin Console |
| http://localhost:4323 | User Dashboard |
| http://localhost:4321/health | Rust API |

Bootstrap admin: `BOOTSTRAP_ADMIN_EMAIL` / `BOOTSTRAP_ADMIN_PASSWORD` from `.env`.

## How auto-update works

Compose merges `docker-compose.yml` (postgres, ports, networks) with `docker-compose.dev.yml` (dev images and mounts).

| Service | Mode | Tool | What is watched |
|---------|------|------|-----------------|
| **api** | Recompile + restart | `cargo-watch` → `reload-api-if-built.sh` | `backend/src`, `migrations`, `Cargo.toml`, `Cargo.lock` |
| **worker** | Recompile + restart | `cargo-watch` → `reload-worker-if-built.sh` | same |
| **admin** | Hot Reload | `next dev` | `apps/admin`, `packages/*` (bind mounts) |
| **user** | Hot Reload | `next dev` | `apps/user`, `packages/*` |
| **postgres** | Stable | — | not restarted on app edits |

### Rust (api / worker)

- Separate containers, separate `cargo watch` processes, separate logs.
- `CARGO_TARGET_DIR`: `target-api` vs `target-worker` volumes (no full rebuild every save).
- Shared `cargo-registry` volume for crates.io cache.
- On build failure, the **previous** binary keeps running (`reload-*-if-built.sh`).
- Old process is stopped via PID file before starting a new binary (no duplicate listeners).

### Next.js (admin / user)

- Dev Dockerfiles run `pnpm install` at **image build** time; `node_modules` stay in anonymous volumes.
- App source and `packages/` are **bind-mounted** from the host.
- `WATCHPACK_POLLING=true` helps file events inside Docker on Linux.
- `next-dev-entrypoint.sh` clears stale `.next` artifacts before `next dev`.

## Commands

```bash
make dev          # up -d --build (all four apps + postgres)
make dev-down     # compose down (volumes kept)
make dev-logs     # follow logs
make dev-status   # ps + dev-stack-check.sh
make dev-build    # rebuild dev images only
make dev-restart  # restart app containers
```

Underlying wrapper: `./scripts/docker-dev.sh` (same as `docker compose -f docker-compose.yml -f docker-compose.dev.yml`).

## Logs

```bash
make dev-logs
# or per service:
./scripts/docker-dev.sh logs -f --tail=100 api
./scripts/docker-dev.sh logs -f --tail=100 worker
./scripts/docker-dev.sh logs -f --tail=100 admin
./scripts/docker-dev.sh logs -f --tail=100 user
```

## When changes do **not** apply

1. **Wrong compose file** — `docker compose up` without the dev overlay runs production images (`pom-market-admin`, `pnpm start`). Sidebar/routes can be weeks out of date. Fix: `make dev` and `make dev-status`.
2. **First Rust compile** — initial `cargo build` inside the container can take several minutes; wait until `/health` responds.
3. **Rust compile error** — watcher logs `[reload-api] build failed`; fix the error; previous API keeps running.
4. **New npm dependency** — add to `package.json` / lockfile → `make dev-build` and `make dev` (re-run `pnpm install` in the image).
5. **Dockerfile.dev / cargo-watch install** — only changes with `make dev-build`.

## When you **must** `docker compose build`

| Change | Action |
|--------|--------|
| `package.json`, `pnpm-lock.yaml` | `make dev-build` then `make dev` |
| `docker/*.Dockerfile.dev`, `docker/*-watch.sh` | `make dev-build` |
| `backend/Cargo.toml` new third-party crate | usually auto; if fetch fails, `make dev-build` |
| Production deploy | use `docker-compose.prod.yml` (out of scope here) |

You do **not** need to rebuild images for edits under `backend/src`, `apps/admin`, `apps/user`, or `packages/`.

## Diagnostics checklist

```bash
curl -s http://127.0.0.1:4321/health
make dev-status
./scripts/docker-dev.sh ps -a
```

Login 500 / API unreachable: see [AGENTS.md](../AGENTS.md) — API may be compiling or exited on migration mismatch; check `docker compose logs api`.

## Redis

The main local stack (`docker-compose.yml`) does not include Redis; nothing to restart for UI/API edits.

## Volumes (preserved on `make dev-down`)

- `postgres-data` — database
- `cargo-target-api`, `cargo-target-worker`, `cargo-registry` — Rust caches
- `capture-data-dev` — dev capture path (if used)

Avoid `docker compose down -v` unless you intend to wipe local DB and caches.