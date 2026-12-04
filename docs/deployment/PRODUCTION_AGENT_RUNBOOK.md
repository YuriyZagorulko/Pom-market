# Production agent runbook — unified backend image

**Audience:** human operator or production agent with explicit approval for each external step.

**Canonical agent policy:** `.cursor/skills/pom-market/SKILL.md` (Git source of truth, CI/CD orchestrator, recovery, verification gates).

**Prerequisites:** CI artifact or local package verified; `release-manifest.json` from **this** build (not an older digest).

**Reference architecture:** [REGISTRY_AND_CI.md](REGISTRY_AND_CI.md), [BACKEND_IMAGE.md](BACKEND_IMAGE.md), [COOLIFY.md](COOLIFY.md).

**Trading / data safety:** `CONFIRM_LIVE_TRADING=false` in compose; no live trading validation in this runbook; **do not** truncate Parquet, reformat HDD, or delete `postgres-data` on routine deploy.

---

## Digest variables (mandatory)

| Variable | Type | Use |
|----------|------|-----|
| `POM_BACKEND_IMAGE` | Registry ref + Git SHA tag | Compose `image:` for migrate/api/worker/capture |
| `POM_BACKEND_IMAGE_CONFIG_DIGEST` | **Image config** (`docker inspect .Id` / container `.Image`) | Fleet check, capture supervisor `POM_BACKEND_IMAGE_DIGEST` |
| `POM_BACKEND_IMAGE_DIGEST` | Alias of config digest | Backward compatibility |
| `POM_REGISTRY_MANIFEST_DIGEST` | **Platform manifest** (after push) | `docker pull repo@sha256:…` only |
| `POM_PULL_PLATFORM` | Default `linux/amd64` | Pull/platform manifest resolution |

**STOP** if anyone sets `POM_BACKEND_IMAGE_DIGEST` to a registry manifest digest.

---

## Phase 0 — Pre-deploy baseline (production hosts)

**Before any image change**, on **VPS** and **capture host** (not a dev laptop):

```bash
SNAP=~/pom-deploy-snapshots/$(date -u +%Y%m%dT%H%MZ)
mkdir -p "$SNAP"
for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture'); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >> "$SNAP/containers.txt"
done
curl -s -H "Authorization: Bearer $CAPTURE_SUPERVISOR_TOKEN" \
  http://127.0.0.1:9471/status | jq .backend_image >> "$SNAP/capture-status.json" 2>/dev/null || true
```

**STOP** if you cannot identify the current running **config** digests to roll back.

**Backup (required before prod deploy):**

- Postgres: `scripts/deploy/backup.sh` (or site standard); confirm restore procedure.
- HDD: filesystem backup policy for `/mnt/pommarket-clob` per ops — **deploy does not modify Parquet** if capture is not recreated.

---

## Phase 1 — Build host (already done locally; repeat if Git changes)

```bash
cd /path/to/Pom-market
git rev-parse HEAD                    # record full SHA
./scripts/deploy/build-backend-image.sh
source .deploy/backend-image.env
./scripts/deploy/verify-backend-image.sh
POM_BACKEND_IMAGE="$POM_BACKEND_IMAGE" bash scripts/deploy/validate-backend-image-compose.sh
```

**Expected:**

- `verify-backend-image: OK … config_digest=sha256:…`
- `built_at` in `backend-manifest.json` matches `POM_BUILD_TIME`
- Binary SHA256s in manifest stable for unchanged Rust sources

**STOP** if verify fails or revision label ≠ `git rev-parse HEAD`.

Copy `.deploy/backend-image.env` to a secure channel for VPS/capture (not public git).

---

## Phase 2 — Registry publish (separate approval)

```bash
source .deploy/backend-image.env
export REGISTRY_IMAGE='ghcr.io/YOUR_ORG/pom-market-backend'
export PULL_PLATFORM=linux/amd64
docker login "$REGISTRY_IMAGE"        # operator only
./scripts/deploy/push-backend-image.sh
source .deploy/backend-image.env      # now includes POM_REGISTRY_MANIFEST_DIGEST
```

**Script guarantees:**

- Push **tag only** (`:${POM_GIT_SHA}`), never `repo@sha256:…` as push destination.
- Resolves **platform** manifest digest (not multi-arch index top-level when index exists).
- Pulls back by manifest, compares **config** digest, runs `verify-backend-image.sh`.

**STOP** if `content mismatch after pull` or digest resolution fails.

---

## Phase 3 — VPS pre-pull (SSH; no Coolify change in this doc step)

```bash
source .deploy/backend-image.env
docker login …                        # if private registry
docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" \
  "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "$POM_BACKEND_IMAGE"
docker image inspect "$POM_BACKEND_IMAGE" --format '{{.Id}}'
# MUST equal POM_BACKEND_IMAGE_CONFIG_DIGEST
```

---

## Phase 4 — Coolify staging / dry-run

1. Set Coolify env: all secrets from `.env.production.example` **plus** all `POM_*` from `.deploy/backend-image.env`.
2. **Custom Start Command** (Advanced):  
   `up -d --no-build --pull missing`

**Critical — `docker-compose.prod.yml` facts:**

- `migrate`, `api`, `worker` share one `POM_BACKEND_IMAGE` (anchor `x-pom-backend`).
- `admin` and `user` have **separate** `build:` Dockerfiles.

**Effect of `--no-build`:** Docker Compose **does not build any service** that declares `build:`, including **admin** and **user**. This runbook **does not** promise automatic frontend rebuild in that mode. Options:

- Pre-build and push admin/user images separately, or
- Use a deploy window that runs backend with `--no-build` and frontends via a follow-up `compose build admin user` (only if product approves split deploy), or
- Staging dry-run validates **backend only** with `--no-build` and known prebuilt admin/user tags already on the host.

**Deploy and read logs.**

**STOP criteria:**

- Any `docker/backend.Dockerfile` **build** for migrate/api/worker during a “prebuilt backend” deploy.
- `migrate` exits non-zero.
- API health not `{"status":"ok"}`.

**PASS criteria for backend dry-run:**

- Migrate exit 0 once; api/worker healthy.
- `docker inspect` migrate/api/worker containers: `.Image` == `POM_BACKEND_IMAGE_CONFIG_DIGEST`.

---

## Phase 5 — Production deploy (separate approval)

Same as Phase 4 on production Coolify resource after staging sign-off.

Post-deploy on VPS:

```bash
./scripts/deploy/verify-backend-fleet-digest.sh /path/to/backend-image.env
curl -fsS http://127.0.0.1:4321/health
```

**Expected fleet:** OK for api, worker, migrate (skip if names differ — set `CONTAINER_PREFIX`).

---

## Phase 6 — Capture host (separate approval; maintenance window)

**Does not modify HDD bind paths or Parquet files** — only container image when recreated.

1. Update repo `.env`: same `POM_*` as VPS (`POM_BACKEND_IMAGE`, config digest vars).
2. Pre-pull (same as Phase 3) on capture host.
3. Update `/etc/pommarket/capture-supervisor.env`:  
   `POM_BACKEND_IMAGE_DIGEST=<POM_BACKEND_IMAGE_CONFIG_DIGEST>` (config, not manifest).
4. Preflight: `./scripts/clob-capture-preflight.sh`
5. Recreate (operator; reconcile alone does **not** pull from registry):

```bash
source .env
docker compose -p pom-market-capture -f docker-compose.capture.yml \
  up -d --no-deps --no-build --force-recreate clob-capture
```

6. Verify:

```bash
./scripts/deploy/verify-backend-fleet-digest.sh /path/to/backend-image.env
curl -s -H "Authorization: Bearer $CAPTURE_SUPERVISOR_TOKEN" \
  http://127.0.0.1:9471/status | jq .backend_image
```

**Expected:** `digest_mismatch: false`, `running_container_image` == config digest.

**STOP** if HDD preflight fails, mount guard errors, or digest mismatch persists after recreate.

Supervisor reconcile runs `up -d --no-deps --no-build --pull never clob-capture` after HDD preflight. The image must already be on disk. `POM_BACKEND_IMAGE` is read from repo `.env` or the supervisor environment.

---

## Phase 7 — Post-deployment verification

| Check | Command / signal | Expected |
|-------|------------------|----------|
| Backend fleet | `verify-backend-fleet-digest.sh` | Same **config** digest on migrate/api/worker/capture (if capture up) |
| API | `GET /health` | `status: ok` |
| User/Admin | `GET /health` (user) | 200 if frontends deployed |
| Capture status | supervisor `/status` | `backend_image.digest_mismatch: false` |
| Live trading | compose env | `CONFIRM_LIVE_TRADING=false` |

---

## Rollback

1. Use Phase 0 snapshot: restore **previous** `POM_BACKEND_IMAGE` + **config** `POM_BACKEND_IMAGE_CONFIG_DIGEST` (and previous manifest digest if pulling from registry).
2. Pull/load previous immutable image; `compose up -d --no-build` on VPS; same on capture if needed.
3. **STOP / escalate** if failed deploy ran **migrate** successfully — schema may be ahead; Postgres restore from backup may be required ([PRODUCTION_DEPLOYMENT.md](../PRODUCTION_DEPLOYMENT.md) §8).

HDD / Parquet unchanged by rollback if capture container only reverted.

---

## Production agent checklist (external gates)

| # | Gate | Who |
|---|------|-----|
| G1 | Approved registry push | Operator |
| G2 | Coolify staging dry-run logs (no backend rebuild) | Operator |
| G3 | Production Coolify deploy | Operator |
| G4 | Capture recreate window | Operator |
| G5 | Fleet + supervisor verification on **production** hosts | Production agent |

---

## Related

- [BACKEND_IMAGE.md](BACKEND_IMAGE.md) — digest semantics, registry flow
- [COOLIFY.md](COOLIFY.md) — domains, secrets
- [CAPTURE_SUPERVISOR.md](../CAPTURE_SUPERVISOR.md) — supervisor behavior