# Unified backend Docker image

One **Git commit** → one **`pom-market-backend:<git-sha>`** image → three executables:

| Binary | Compose service | File |
|--------|-----------------|------|
| `pom-api` | `api`, `migrate` | `docker-compose.prod.yml` |
| `pom-worker` | `worker` | `docker-compose.prod.yml` |
| `pom-clob-capture` | `clob-capture` | `docker-compose.capture.yml` |

## Why API/worker updated but capture did not (historical)

1. **Floating tags:** `pom-market-api:prod` and `pom-market-worker:prod` were different names; Coolify rebuild overwrote only the app stack.
2. **Separate compose:** Capture runs from `docker-compose.capture.yml` on the HDD host via supervisor — not redeployed with Coolify.
3. **Same Dockerfile, different deploy cadence:** Capture reused an old local `:prod` tag until someone ran `docker compose build` on the capture host.
4. **No digest pinning:** Nothing compared running container `Image` to the revision built from Git.

## Build (immutable)

```bash
./scripts/deploy/build-backend-image.sh
source .deploy/backend-image.env
```

Produces:

- Tag: `pom-market-backend:<12-char-sha>`
- File: `.deploy/backend-image.env` with `POM_BACKEND_IMAGE`, `POM_BACKEND_IMAGE_DIGEST`, `POM_GIT_SHA*`
- OCI labels: `org.opencontainers.image.revision`, `io.pommarket.git.sha`
- Manifest: `/usr/local/share/pom-market/backend-manifest.json` (SHA256 per binary)

Verify:

```bash
./scripts/deploy/verify-backend-image.sh
./scripts/deploy/validate-backend-image-compose.sh
```

## Deploy runbook

### VPS (Coolify / `docker-compose.prod.yml`)

1. Checkout deploy Git SHA.
2. `build-backend-image.sh` on the build machine (or CI); push to registry if hosts pull remotely.
3. Set Coolify env from `.deploy/backend-image.env` (all `POM_*` vars).
4. Deploy compose (api, worker, migrate use `<<: *pom_backend`).
5. `docker compose ... up -d --no-build` if image pre-loaded, or `--build` with `POM_REQUIRE_GIT_SHA=1` and build-args.

### Capture host

1. Copy/pull **the same** `POM_BACKEND_IMAGE` / digest as VPS.
2. `source .deploy/backend-image.env`
3. `docker compose -f docker-compose.capture.yml up -d --no-deps clob-capture` (supervisor does this on reconcile).
4. Set `POM_BACKEND_IMAGE_DIGEST` in `pom-capture-supervisor` unit env — supervisor `/status` exposes `backend_image.digest_mismatch`.

### Post-deploy checks

```bash
./scripts/deploy/verify-backend-fleet-digest.sh .deploy/backend-image.env
curl -s http://127.0.0.1:9471/status | jq .backend_image
```

Each service may restart independently; **image digest must match** across api, worker, and clob-capture.

## Compose contract

`POM_BACKEND_IMAGE` is **required** in production compose files. Local dev may set a placeholder or run `build-backend-image.sh` once.

Do **not** use `pom-market-api:prod` or `pom-market-worker:prod` for new deploys.

## Cache

Dockerfile order: `Cargo.toml` + `Cargo.lock` → `src` / `migrations` / `tests` → `cargo build --release --locked`. Any Rust change invalidates the build layer. Image labels/manifest run in a final layer after copying binaries (cheap rebuild when only labels change if binaries cached — rare).