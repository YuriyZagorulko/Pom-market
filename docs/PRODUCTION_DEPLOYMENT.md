# Production deployment — POM Market

Repository-prepared guide for the **first production deploy**. This document does **not** deploy anything by itself. Production hosts, Coolify, and the Seagate HDD are configured by an operator after review.

**Related files**

| Artifact | Purpose |
|----------|---------|
| `docker-compose.prod.yml` | Core stack + **API read-only CLOB catalog mount** (single Coolify file) |
| `docs/deployment/CLOB_COOLIFY_STORAGE.md` | HDD binds, env, worker retention decision |
| `docker-compose.capture.yml` | CLOB capture only (manual start) |
| `.env.production.example` | Env template (no secrets) |
| `scripts/deploy/validate.sh` | Pre-flight validation |
| `scripts/deploy/migrate.sh` | One-shot migrations |
| `docs/deployment/MIGRATIONS.md` | Migration details |
| `docs/deployment/COOLIFY.md` | Coolify UI steps |
| `docs/deployment/BACKEND_IMAGE.md` | Unified backend build, registry push/pull, fleet digest |
| `docs/PRODUCTION_READINESS.md` | Checklist with DONE/PARTIAL/BLOCKED |

## 1. Architecture

```mermaid
flowchart TB
  subgraph public [Public HTTPS via reverse proxy]
    U[User Dashboard :4323]
    A[Admin Console :4322]
    APIopt[API optional :4321]
  end
  subgraph internal [Docker network internal]
    API[api pom-api]
    W[worker pom-worker]
    PG[(postgres)]
    M[migrate one-shot]
  end
  subgraph capture [Separate compose — manual]
    CAP[pom-clob-capture]
    HDD[(Host bind /mnt/pommarket-clob/market_capture)]
  end
  U -->|proxy /api/*| API
  A -->|proxy /api/*| API
  APIopt --> API
  W --> PG
  API -->|read-only catalog| HDD
  API --> PG
  M --> PG
  CAP -->|read-write capture| HDD
  CAP -.->|worker DB desired_tokens| PG
```

**Not in `docker-compose.prod.yml`:** `pom-clob-capture`. Capture shares the Docker network `pom-market_internal` with the app stack when started via `scripts/clob-capture-up.sh`.

### Service matrix

| Service | Image / build | Port | Published | Restart | Health |
|---------|---------------|------|-----------|---------|--------|
| postgres | `postgres:16-alpine` | 5432 | **No** | unless-stopped | `pg_isready` |
| migrate | unified `pom-market-backend:<git-sha>` ([BACKEND_IMAGE.md](deployment/BACKEND_IMAGE.md)) | — | No | **no** | exit 0 |
| api | same digest as migrate | 4321 | Via proxy (optional) | unless-stopped | `GET /health` |
| worker | same digest as migrate | — | **No** | unless-stopped | curl → api health |
| admin | `docker/admin.Dockerfile` | 4322 | Yes | unless-stopped | HTTP `/` |
| user | `docker/user.Dockerfile` | 4323 | Yes | unless-stopped | `GET /health` |
| clob-capture | backend image, uid 65534 | — | No | **no** | mount guard + DB health |

**Trading safety:** `CONFIRM_LIVE_TRADING=false` in compose env for api/worker/capture. GDSM is paper-only; copy strategies default per product rules.

## 2. Domains (Coolify)

| Surface | Example hostname | Notes |
|---------|------------------|--------|
| **User Dashboard** | **`https://market.pomvix.com`** | Primary product URL (set `USER_ORIGIN` / `APP_BASE_URL`) |
| Admin | `https://pommarket-admin.pomvix.com` | Example; set `ADMIN_ORIGIN` to your chosen host |
| Public API | `https://pommarket-api.pomvix.com` | Optional; `PUBLIC_API_ORIGIN` for CORS |

`market.pomvix.com` is an additional hostname for the user app (the same service as `pommarket.pomvix.com`). The deploy keeps it in the Coolify user domains (`POM_MARKET_DOMAIN`) so Traefik has a router and a certificate; without that entry Cloudflare returns 526 (origin default certificate). `pommarket.pomvix.com` remains the primary.

If Admin or API hostnames are not final, define them in Coolify before first login and update `.env` — API validates origins in production.

Internal API URL for Next.js: **`http://api:4321`** (`API_INTERNAL_URL`), never the public API hostname.

## 3. Environment

Copy `.env.production.example` → `.env` on the server. Run `./scripts/generate-secrets.sh` for passwords and keys.

Validate before build:

```bash
COMPOSE_FILE=docker-compose.prod.yml bash scripts/deploy/validate.sh
```

Full variable reference: `docs/deployment/ENVIRONMENT.md`.

**Never commit** `.env`. `POSTGRES_PASSWORD`, JWT, encryption, and Brevo keys are secrets.

## 4. First deploy order

1. **DNS** → VPS / Coolify proxy IP (`market`, admin, optional api).
2. **Volume** `postgres-data` persistent on Coolify.
3. **Env** all required variables; `ENVIRONMENT=production`.
4. **Validate** `scripts/deploy/validate.sh`.
5. **Deploy compose** `docker-compose.prod.yml`:
   ```bash
   docker compose -f docker-compose.prod.yml up -d --build
   ```
   - `migrate` runs → `pom-api --migrate-only` (applies embedded SQLx head; see [deployment/MIGRATIONS.md](deployment/MIGRATIONS.md))
   - `api` / `worker` start only after migrate **success** — **same image revision** for both binaries
   - `user` / `admin` images after API is healthy (proxy to `http://api:4321`)
6. **Health**
   - `curl -fsS https://market.pomvix.com/health` (user app)
   - `curl -fsS http://api:4321/health` (from inside network)
   - Admin `/` loads; login with bootstrap admin → **change password**
7. **Migrations verify** — see `docs/deployment/MIGRATIONS.md`.

Local prod-like smoke (loopback only):

```bash
docker compose -f docker-compose.prod.yml -f docker-compose.prod-local-ports.yml up -d --build
```

## 5. HDD and CLOB capture

Production disk (do not change without cause):

| Setting | Value |
|---------|--------|
| UUID | `2074496e-f50e-431a-a74d-1abe609ee656` |
| Host mount | `/mnt/pommarket-clob` |
| Capture dir | `/mnt/pommarket-clob/market_capture` → container `/data/market_capture` |
| Marker | `/mnt/pommarket-clob/market_capture/.pommarket_hdd_mounted` |
| Guard | `CLOB_CAPTURE_MOUNT_GUARD=1` in `docker-compose.capture.yml` |

**fstab:** mount by `UUID=2074496e-f50e-431a-a74d-1abe609ee656`, not unstable `/dev/sdX`.

### Fail-closed behaviour (code)

- `backend/src/clob_capture/mount_guard.rs`: requires mount point, ext4, marker file, UUID match via `/dev/disk/by-uuid` bind mount.
- No fallback directory on SSD; process exits if guard fails.
- During capture, `drive.rs` re-checks mount every ~2s; `storage_unavailable` stops the WebSocket loop gracefully.
- Compose `bind.create_host_path: false` — will not create capture path on root filesystem.

### Operator procedure (after app stack is healthy)

1. `bash scripts/clob-capture-hdd-check.sh` — must print `capture hdd ok` (or full `bash scripts/clob-capture-preflight.sh` before up).
2. Create marker **once** on host if missing: `touch /mnt/pommarket-clob/market_capture/.pommarket_hdd_mounted`.
3. Ensure capture dir owned/writable by uid **65534** (`nobody` in container).
4. `bash scripts/clob-capture-up.sh` — starts only `clob-capture`.
5. Status: `bash scripts/clob-capture-status.sh`
6. Stop: `bash scripts/clob-capture-down.sh`

**UI “enable capture”** toggles DB settings; it does **not** start the container. Recording targets come from the Historical Data watchlist only: `desired_tokens()` is watchlist-only (`record_enabled` markets). Capture V2 is an independent universal archive; copy-trading and other strategy markets do not control persistent capture (`strategy_market_tokens()` is catalog/strategy metadata only, never capture authorization).

Optional archive collectors (`rtds`, `data-api`, `polygon`): profile `archive` in capture compose — separate from default CLOB socket.

## 6. Historical Data (operations)

Admin/User: `/historical-data` (storage, quality, audit, import).

Flow:

1. Import market → watchlist / catalog (`0051_historical_data_catalog.sql`).
2. Set **record_enabled** per market (distinct from global capture enable).
3. `desired_tokens()` for WebSocket subscription and Capture V2 scope is the watchlist only (`record_enabled` markets); copy/strategy markets are catalog metadata and never authorize or manage Capture V2 recording.
4. **Capture process must be running** for parquet segments on HDD.
5. Purge/import/quality APIs read catalog + on-disk segments under guarded `CLOB_CAPTURE_DATA_DIR`.
6. **`docker-compose.prod.yml`** already mounts the HDD into **api** read-only with `CLOB_CAPTURE_CATALOG_READ_ONLY=1` (fail-closed without mount/marker/UUID; no write probe). Coolify uses that file only — see `docs/deployment/CLOB_COOLIFY_STORAGE.md`.

Catalog lives in **PostgreSQL** (survives container recreate). Removing a catalog row does **not** auto-delete parquet on HDD (purge is explicit with `confirm: DELETE`).

## 7. Persistent volumes

| Volume / bind | Data |
|---------------|------|
| `postgres-data` | All application state, catalog, GDSM, copy trading |
| Host HDD bind | CLOB parquet, checkpoints, capture health files |

Backups: `scripts/deploy/backup.sh` / `restore.sh` (Postgres). HDD: filesystem-level backup of `/mnt/pommarket-clob`.

## 8. Updates and rollback

**Full procedure:** [docs/deployment/BACKEND_IMAGE.md](deployment/BACKEND_IMAGE.md) (registry primary; `docker save`/`load` alternative).

**Update app version (summary)**

1. **Pre-deploy:** snapshot running container image digests on VPS and capture (production hosts only).
2. Build host: `build-backend-image.sh` → verify → `push-backend-image.sh` (registry) → confirm registry digest matches local.
3. Coolify / VPS: set `POM_*`, pull `repo@sha256:…`, `compose up -d --no-build` (avoid second backend build).
4. `validate.sh` + migration head check; migrate runs once per deploy.
5. Capture host: same digest, pre-pull, recreate `clob-capture`; supervisor `POM_BACKEND_IMAGE_DIGEST`; verify `digest_mismatch: false`.
6. If migrate fails — **stop**; do not force api/worker.

**Rollback**

- Pin **previous production digest** via `POM_BACKEND_IMAGE` + `POM_BACKEND_IMAGE_DIGEST` (compose requires both — no silent return to `:prod` tags).
- If new migration applied successfully, rollback may require DB restore from backup — migrations are not auto-reverted.
- Capture HDD / Parquet unchanged; only container image rolls back.

## 9. Monitoring (minimal)

| Signal | How |
|--------|-----|
| API | `GET /health` |
| Worker | Indirect via api healthcheck in compose |
| Postgres | `pg_isready` |
| Capture | Admin capture UI + `clob_capture` health in DB; logs `storage_unavailable` / `insufficient_storage` |
| HDD | `clob-capture-hdd-check.sh`, `df -h /mnt/pommarket-clob` |
| Disk space | Historical Data → Storage tab |

Structured logs: `LOG_FORMAT=json` on api/worker/capture.

## 10. Troubleshooting

| Symptom | Check |
|---------|--------|
| api/worker exit on start | Migration checksum / ledger; `verify-migration-checksums.sh` |
| migrate failed | `docker compose logs migrate` |
| Login 500 | API down / build failed |
| Capture won’t start | HDD check script output; marker; UUID mount |
| No parquet | Capture container running? `record_enabled`? Global capture enabled? |
| CORS errors | `USER_ORIGIN`, `ADMIN_ORIGIN`, `PUBLIC_API_ORIGIN` match browser URL |

## 11. Security summary

- Postgres **not** port-published in prod compose.
- Live trading requires explicit `CONFIRM_LIVE_TRADING` (compose forces false).
- Secrets only via env; production rejects `CHANGE_ME` and short JWT keys (`validate.sh`).
- Capture runs as uid **65534**; backend api/worker as **nobody**.
- Next.js admin/user production images run as **`node`** user.

---

**Confirmation for operators:** Deploying this stack does not enable live orders or start capture until you run the HDD preflight and `clob-capture-up.sh` separately.