# POM Market backend release — VPS handoff (no secrets)

**Application SHA (main):** `4d82870547ec7b969c22deff1d090a41a4921805` (short `4d82870547ec`)

Use files from CI artifact `pom-backend-release-<run_id>` after green **Build and verify**, or from this folder once populated from CI.

## 1. Copy package to VPS (operator)

```bash
RELEASE_DIR="release-artifacts/4d82870"
scp "${RELEASE_DIR}/release-manifest.json" \
    "${RELEASE_DIR}/backend-image.env" \
    "${RELEASE_DIR}/SHA256SUMS" \
    user@YOUR_VPS:/tmp/pom-backend-release/
```

## 2. On VPS — verify checksums

```bash
cd /tmp/pom-backend-release
sha256sum -c SHA256SUMS
```

## 3. Immutable pull (after GHCR publish)

From `backend-image.env` / `release-manifest.json` `deploy_env`:

```bash
source /tmp/pom-backend-release/backend-image.env
export POM_PULL_PLATFORM="${POM_PULL_PLATFORM:-linux/amd64}"
docker pull "${POM_REGISTRY_IMAGE}:${POM_GIT_SHA}"
# Or by manifest digest:
# docker pull "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
```

## 4. Config digest gate (fleet identity)

```bash
source /tmp/pom-backend-release/backend-image.env
docker image inspect "${POM_REGISTRY_IMAGE}:${POM_GIT_SHA}" --format '{{.Id}}'
# Must equal POM_BACKEND_IMAGE_CONFIG_DIGEST in env/manifest
```

## 5. Binary verification (content identity)

```bash
source /tmp/pom-backend-release/backend-image.env
VERIFY_BACKEND_BINARIES_FILE=/tmp/pom-backend-release/expected-binaries.json \
  bash scripts/deploy/verify-backend-binaries.sh
```

(`expected-binaries.json` optional; default verify checks manifest vs live binaries in image.)

## 6. Compose deploy (image-only — separate production gate)

```bash
source /tmp/pom-backend-release/backend-image.env
export POSTGRES_PASSWORD="${POSTGRES_PASSWORD:?set from production secrets}"
# Prod stack (Coolify / VPS) — do not run migrate or recreate capture without runbook:
docker compose -f docker-compose.prod.yml --env-file .env.production up -d --no-build
```

See `docs/deployment/PRODUCTION_AGENT_RUNBOOK.md` before any production cutover.