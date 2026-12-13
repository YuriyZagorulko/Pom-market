# Unified backend Docker image — deployment runbook

One **Git commit** → one **published image digest** → three executables on all hosts:

| Binary | Compose service | File |
|--------|-----------------|------|
| `pom-api` | `api`, `migrate` | `docker-compose.prod.yml` |
| `pom-worker` | `worker` | `docker-compose.prod.yml` |
| `pom-clob-capture` | `clob-capture` | `docker-compose.capture.yml` |

**Reference package (example — replace with your build):**

| Field | Example |
|-------|---------|
| Git SHA (full) | `a9e4d8afc9c6d4dc4d8ad7801afe5c56fe98cbf6` |
| Local tag | `pom-market-backend:a9e4d8afc9c6` |
| Image **config** digest (build / fleet) | `sha256:d5afc44730125eb047de6989cb422c1461ff62e9de1fc052936f696c9ff91134` |
| Registry **manifest** digest (pull pin) | Set only after `push-backend-image.sh` → `POM_REGISTRY_MANIFEST_DIGEST` |

---

## Digest semantics (do not mix types)

Docker and OCI use several different digests. POM Market stores them in **separate env vars**.

| Concept | What it is | Used for | Env var |
|---------|------------|----------|---------|
| **Image config digest** | SHA256 of the OCI **image config** JSON (`docker image inspect --format '{{.Id}}'`) | Running container `docker inspect … .Image`, supervisor `digest_mismatch`, `verify-backend-fleet-digest.sh` | `POM_BACKEND_IMAGE_CONFIG_DIGEST` (= legacy alias `POM_BACKEND_IMAGE_DIGEST`) |
| **Registry image manifest digest** | SHA256 of the **manifest** pushed to the registry (per-platform manifest when tag points at an index) | `docker pull repo@sha256:…` on VPS/capture | `POM_REGISTRY_MANIFEST_DIGEST` |
| **Manifest list / index digest** | SHA256 of a multi-arch **index** (e.g. `nginx:alpine` on Docker Hub) | Tag-level metadata; **not** what `docker pull repo@index` should use on a single-arch VPS | Do **not** store as deploy pin — resolve platform manifest via `push-backend-image.sh` |
| **Binary integrity manifest** | `backend-manifest.json` inside the image (SHA256 of `pom-api` / `pom-worker` / `pom-clob-capture`) | Local build verification via `verify-backend-image.sh` | In-image file, not an env var |

**Wrong (never do this):** compare registry manifest digest to image config digest — they **differ** for the same content (e.g. nginx platform manifest `sha256:5484…` vs config `sha256:ad0c…`).

**Registry integrity algorithm** (`push-backend-image.sh`):

1. Push tag only: `docker push ${REGISTRY_IMAGE}:${POM_GIT_SHA}`.
2. Resolve **platform manifest digest** (`POM_REGISTRY_MANIFEST_DIGEST`, default `linux/amd64`).
3. `docker pull --platform … ${REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}`.
4. Compare pulled image **config** digest to build host `POM_BACKEND_IMAGE_CONFIG_DIGEST`.
5. Run `verify-backend-image.sh` (labels + `backend-manifest.json` + binary SHA256).

**Fleet integrity:** after containers run, `verify-backend-fleet-digest.sh` compares each container's `.Image` to `POM_BACKEND_IMAGE_CONFIG_DIGEST`.

---

## Primary flow (registry) — recommended

Use this for production. Do **not** mix registry pull with ad‑hoc `docker save`/`load` on the same deploy.

### Phase A — Build host (once per release)

```bash
git checkout <deploy-sha>   # e.g. a9e4d8afc9c6d4dc4d8ad7801afe5c56fe98cbf6
./scripts/deploy/build-backend-image.sh
source .deploy/backend-image.env
./scripts/deploy/verify-backend-image.sh
POM_BACKEND_IMAGE="$POM_BACKEND_IMAGE" bash scripts/deploy/validate-backend-image-compose.sh
```

Artifacts:

- Local image: `pom-market-backend:<12-char-sha>`
- `.deploy/backend-image.env` — `POM_BACKEND_IMAGE_CONFIG_DIGEST` (config digest on build host)
- `/usr/local/share/pom-market/backend-manifest.json` inside the image (SHA256 per binary)

### Phase B — Publish to registry (requires operator approval)

Set your registry repository (immutable **Git SHA tag only** — no `:prod`, no `:latest` for backend):

```bash
source .deploy/backend-image.env
export REGISTRY_IMAGE='ghcr.io/YOUR_ORG/pom-market-backend'   # example; use your registry path
export IMAGE_TAG="${POM_GIT_SHA}"                               # e.g. a9e4d8afc9c6
```

**Correct steps** (do **not** `docker tag`/`docker push` to `repo@sha256:…` — that syntax is invalid for tag/push):

```bash
REGISTRY_IMAGE="$REGISTRY_IMAGE" ./scripts/deploy/push-backend-image.sh
```

**Pull on production/capture hosts** — pin **registry manifest** digest (not config digest):

```bash
source .deploy/backend-image.env
docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" \
  "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "$POM_BACKEND_IMAGE"
```

Compose uses `POM_BACKEND_IMAGE=${REGISTRY_IMAGE}:${IMAGE_TAG}`. Fleet/supervisor use **`POM_BACKEND_IMAGE_CONFIG_DIGEST`** (unchanged after push if content matches).

### Phase C — Coolify / VPS

See [Coolify integration](#coolify-integration) below. Summary:

- Use **published** `${REGISTRY_IMAGE}:${IMAGE_TAG}` in Coolify env.
- Set **`POM_BACKEND_IMAGE_CONFIG_DIGEST`** / **`POM_BACKEND_IMAGE_DIGEST`** from build/push env (config digest).
- Set **`POM_REGISTRY_MANIFEST_DIGEST`** for pre-deploy `docker pull …@sha256:…` (not interchangeable with config digest).
- Deploy so backend services **pull** the prebuilt image and **do not** run a second `docker compose build` for `migrate` / `api` / `worker`.

### Phase D — Capture host

1. Same `POM_*` values in repo **`.env`** (compose `env_file` for `docker-compose.capture.yml`).
2. `docker login` if registry is private.
3. `docker pull` using `POM_REGISTRY_MANIFEST_DIGEST` and tag as above.
4. `./scripts/deploy/verify-backend-image.sh` (optional on host).
5. Update supervisor env (`POM_BACKEND_IMAGE_DIGEST`); see [Capture host](#capture-host).

### Phase E — Post-deploy verification (read-only)

```bash
source .deploy/backend-image.env
./scripts/deploy/verify-backend-fleet-digest.sh .deploy/backend-image.env
curl -s -H "Authorization: Bearer $CAPTURE_SUPERVISOR_TOKEN" http://127.0.0.1:9471/status | jq .backend_image
```

`digest_mismatch` must be **false** before treating capture as aligned with the fleet.

---

## Alternative flow — `docker save` / `docker load` (air gap only)

Use when **no registry** is available. **Do not** combine with registry pull on the same release.

**Build host:**

```bash
source .deploy/backend-image.env
docker save "$POM_BACKEND_IMAGE" -o "pom-market-backend-${POM_GIT_SHA}.tar"
# Transfer .tar + .deploy/backend-image.env over secure channel (checksum the tar).
```

**VPS and capture host:**

```bash
docker load -i pom-market-backend-<sha>.tar
source .deploy/backend-image.env
docker image inspect "$POM_BACKEND_IMAGE" --format '{{.Id}}'   # must equal POM_BACKEND_IMAGE_CONFIG_DIGEST
```

Then deploy with `--no-build` (VPS) and pull-less capture update. Re-run `verify-backend-fleet-digest.sh` on each host.

---

## Coolify integration

`docker-compose.prod.yml` defines backend services with **both** `image: ${POM_BACKEND_IMAGE}` and `build: docker/backend.Dockerfile`. If Coolify (or plain `docker compose up --build`) runs a **build**, VPS will produce a **new** image that may differ from the build-host/registry digest — breaking fleet parity with capture.

### Required Coolify environment (backend)

| Variable | Required | Value / notes |
|----------|----------|----------------|
| `POM_BACKEND_IMAGE` | **Yes** | e.g. `ghcr.io/YOUR_ORG/pom-market-backend:a9e4d8afc9c6` (registry path + Git SHA tag) |
| `POM_BACKEND_IMAGE_CONFIG_DIGEST` | **Yes** for fleet / supervisor | Image config digest (e.g. `sha256:d5afc447…` for reference build) |
| `POM_BACKEND_IMAGE_DIGEST` | Alias | Same as `POM_BACKEND_IMAGE_CONFIG_DIGEST` |
| `POM_REGISTRY_MANIFEST_DIGEST` | **Yes** for pull pin | Platform manifest digest from `push-backend-image.sh` (≠ config digest) |
| `POM_GIT_SHA` | Yes if build runs (avoid) | Short SHA; match Git checkout |
| `POM_GIT_SHA_FULL` | Yes if build runs (avoid) | Full SHA |
| `POM_BUILD_TIME` | Optional | Label metadata |
| `POM_REQUIRE_GIT_SHA` | Optional on VPS | `1` only when building on server — **prefer `0` or no rebuild** |

Plus all existing secrets from `.env.production.example` (Postgres, JWT, origins, etc.).

### Coolify UI — avoid duplicate backend build

Exact labels vary by Coolify version; configure the **Docker Compose** resource so deploy behaves like **`docker compose up -d --pull never --no-build`** for backend services:

1. **Registry:** Settings → Docker Registries — add `ghcr.io` (or your registry); use read-only credentials on the VPS.
2. **Env:** Paste all `POM_*` from verified `.deploy/backend-image.env` (both config + registry manifest digests).
3. **Disable compose build for backend** (required for fleet parity — see [Coolify deployment gate](#coolify-deployment-gate)):
   - **Application → Advanced → Custom Start Command** replacing default compose up with `up -d --no-build --pull never` (Coolify still injects `-f` / env-files when configured), **or**
   - Pre-deploy on server: `docker pull "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"` then deploy with custom start using `--no-build`.
4. **Do not** rely on Coolify “rebuild on git push” alone to refresh capture — capture is outside this compose file ([CLOB capture](#capture-host)).
5. **Admin / user** images are built by CI from the release commit (`frontend-images` job) and pulled by digest like the backend (`POM_ADMIN_*`, `POM_USER_*`); compose has no `build:` for them either. See [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md).

### What Coolify must not do

| Risk | Mitigation |
|------|------------|
| Rebuild `migrate`/`api`/`worker` from Git on VPS | `--no-build` + pre-pulled registry image |
| Override `POM_BACKEND_IMAGE` with an internal Coolify tag | Set explicit registry reference in Coolify env |
| Deploy without `POM_BACKEND_IMAGE` | Compose fails at parse (`:?`); fix env before redeploy |

### Manual VPS commands (SSH — operator only)

After Coolify env is set and image is on the host:

```bash
cd /path/to/Pom-market   # or Coolify checkout path
set -a && source .env && set +a   # Coolify-managed .env includes POM_*

docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" \
  "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "$POM_BACKEND_IMAGE"

docker compose -f docker-compose.prod.yml up -d --no-deps --no-build --pull never migrate api worker historical-replay-worker
./scripts/deploy/verify-backend-fleet-digest.sh /path/to/backend-image.env
```

`verify-backend-fleet-digest.sh` checks **config** digest (`POM_BACKEND_IMAGE_CONFIG_DIGEST`), not `POM_REGISTRY_MANIFEST_DIGEST`.

---

## Coolify deployment gate

**Update (2026-12-12):** backend services no longer declare `build:` and set `pull_policy: never`; the table below is kept for history. Current rules: [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md) §6.

**Historical repository fact:** `docker-compose.prod.yml` defined **`build:`** on `migrate`, `api`, `worker`, **and** `admin`, `user`. Coolify’s Git **Docker Compose** application ([docs](https://coolify.io/docs/knowledge-base/docker/compose)) parses compose and, on default deploy, runs compose **build/up** for every service with a `build` stanza. Coolify also injects build-args for services that declare `build:`.

| Question | Answer |
|----------|--------|
| Can Coolify deploy a **prebuilt** backend without rebuilding it? | **Only with operator configuration** — default behavior is **not** guaranteed to skip backend build. |
| Does Coolify always run `docker compose build` before up? | **Effectively yes** on default pipeline when `build:` is present (unless overridden). |
| How to skip backend rebuild? | **Custom Start Command**: e.g. `up -d --no-build --pull never` (verify in deployment logs). Pre-pull `POM_REGISTRY_IMAGE@POM_REGISTRY_MANIFEST_DIGEST` on the server. |
| Can frontends still auto-build? | **No** (since the unified release) — admin and user have no `build:`; CI builds them from the release commit and the cutover pulls them by digest. |
| One backend digest for migrate/api/worker? | Guaranteed when all three use the same `POM_BACKEND_IMAGE` **and** the same pulled image is used (`--no-build` + image present). Compose anchor `x-pom-backend` already enforces one `image:` reference. |

**Safe Coolify integration (recommended):**

1. Build host publishes backend; record `POM_REGISTRY_MANIFEST_DIGEST` + `POM_BACKEND_IMAGE_CONFIG_DIGEST`.
2. Coolify → Docker Registry (read-only).
3. Coolify env: full `POM_*` + existing secrets.
4. **Custom Start Command** (Advanced): `up -d --no-build --pull never` — confirm in logs that migrate/api/worker did **not** rebuild.
5. If backend build still appears in logs, **stop** and fix command before production traffic.

**Gate:** do **not** approve production deploy until a **dry-run** Coolify deployment log shows backend services starting from the registry-pulled image without a Dockerfile build step for `docker/backend.Dockerfile`.

---

## Capture host

Capture is **not** in Coolify. Supervisor is the only component allowed to `docker compose up` for `clob-capture` ([CAPTURE_SUPERVISOR.md](../CAPTURE_SUPERVISOR.md)).

### Compose contract

`docker-compose.capture.yml` uses the same `x-pom-backend` anchor as prod. Repo **`.env`** must include:

```env
POM_BACKEND_IMAGE=ghcr.io/YOUR_ORG/pom-market-backend:a9e4d8afc9c6
POM_BACKEND_IMAGE_CONFIG_DIGEST=sha256:…   # image config — fleet + supervisor
POM_BACKEND_IMAGE_DIGEST=sha256:…       # same as CONFIG (alias)
POM_REGISTRY_MANIFEST_DIGEST=sha256:… # pull pin (from push-backend-image.sh)
POM_GIT_SHA=a9e4d8afc9c6
POM_GIT_SHA_FULL=a9e4d8afc9c6d4dc4d8ad7801afe5c56fe98cbf6
```

**Unchanged on image update:** HDD bind `/mnt/pommarket-clob/market_capture`, UUID guard, `user: 65534:65534`, `restart: "no"`, external network `pom-market_internal`, Parquet on disk.

### Supervisor env (`/etc/pommarket/capture-supervisor.env` or unit `EnvironmentFile`)

Add (minimum for digest visibility):

```env
POM_BACKEND_IMAGE_DIGEST=sha256:…   # image **config** digest — same as VPS (not manifest)
```

The cutover merges the release `POM_*` here and removes old capture pin keys. The supervisor reads `POM_BACKEND_IMAGE` from the repo **`.env`** first, then from this environment.

### Reconcile behavior (important)

Supervisor runs:

```text
docker compose --project-directory "$CAPTURE_REPO_ROOT" --env-file "$CAPTURE_REPO_ROOT/.env" \
  -p pom-market-capture -f docker-compose.capture.yml \
  up -d --no-deps --no-build --pull never clob-capture
```

- `--no-build --pull never` is fixed in supervisor code for production compose files. Reconcile does **not** build or pull.
- `POM_BACKEND_IMAGE` is taken from the repo `.env`, otherwise from the supervisor process environment, and forwarded into the compose process as both `POM_BACKEND_IMAGE` and `POM_CAPTURE_IMAGE`. A leftover capture pin is ignored. If it is missing, compose is not invoked.
- The supervisor binary ships in the release backend image; every deploy installs it on the host (sha256 checked against the release manifest) and restarts the unit.
- The image must already be on the capture host (`docker pull` / `docker load` during the deploy window). HDD preflight still runs before `up`.
- **`digest_mismatch`** on `GET /status` compares `POM_BACKEND_IMAGE_DIGEST` to the **running container’s** image ID — informational; reconcile does **not** auto-upgrade to an unknown image. Operator must pull + recreate during a maintenance window.

### Capture update sequence (operator — maintenance window)

```bash
cd "$CAPTURE_REPO_ROOT"
set -a && source .env && set +a
docker login ghcr.io   # if private

# Pull pinned digest (registry flow)
docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" \
  "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "$POM_BACKEND_IMAGE"

./scripts/deploy/verify-backend-image.sh
./scripts/clob-capture-preflight.sh

# Manual recreate (supervisor may also up if desired=running — prefer controlled recreate once)
docker compose -p pom-market-capture -f docker-compose.capture.yml up -d --no-deps --no-build --force-recreate clob-capture

./scripts/deploy/verify-backend-fleet-digest.sh .deploy/backend-image.env
curl -s -H "Authorization: Bearer $CAPTURE_SUPERVISOR_TOKEN" http://127.0.0.1:9471/status | jq .backend_image
```

Do **not** run `/reconcile` or change desired recording state unless that is part of your approved change window.

---

## Pre-deploy rollback baseline (mandatory)

Before changing production images, on **each host** (VPS + capture), record **live** state — **never** use a developer laptop’s `docker images` as production truth.

**VPS (container names may differ — use `docker ps`):**

```bash
mkdir -p ~/pom-deploy-snapshots/$(date -u +%Y%m%dT%H%MZ)
SNAP=~/pom-deploy-snapshots/$(date -u +%Y%m%dT%H%MZ)
for c in $(docker ps --format '{{.Names}}' | grep -E 'api|worker|migrate'); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}} config={{.Config.Image}}' | tee -a "$SNAP/vps-containers.txt"
done
git rev-parse HEAD 2>/dev/null | tee "$SNAP/vps-git.txt" || true
```

**Capture host:**

```bash
SNAP=~/pom-deploy-snapshots/$(date -u +%Y%m%dT%H%MZ)
docker inspect pom-market-capture-clob-capture-1 --format 'image={{.Image}} config={{.Config.Image}}' | tee "$SNAP/capture-container.txt"
curl -s -H "Authorization: Bearer $CAPTURE_SUPERVISOR_TOKEN" http://127.0.0.1:9471/status | jq .backend_image | tee "$SNAP/capture-status.json"
```

Store `SNAP/` off-host. Confirm you can **pull or load** the recorded digests before deploying.

### Rollback procedure

Preferred: dispatch `production-deploy.yml` with the older `release_run_id` and its full SHA; the cutover pulls the older release by its manifest digest after the same preflight. Schema rules and steps: [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md) §4. The manual procedure below is the fallback.

Modern compose **requires** `POM_BACKEND_IMAGE` (no silent return to `pom-market-api:prod`). Roll back by **pinning the previous verified digest**, not by removing env vars.

1. From `SNAP/`, pick the pre-deploy **image ID / digest** for each tier.
2. Build or locate an image that matches that digest (registry tag from previous release, or `docker save` archive from that release).
3. Set Coolify / `.env` to previous **`POM_BACKEND_IMAGE`** + **`POM_BACKEND_IMAGE_DIGEST`** (pair from snapshot).
4. VPS: `docker compose -f docker-compose.prod.yml up -d --no-build` after pull/load.
5. Capture: same digest as VPS; `force-recreate` `clob-capture` if needed.
6. `verify-backend-fleet-digest.sh` + health checks.
7. If **migrate** on the failed deploy succeeded, DB schema may be ahead of rolled-back **code** — restore Postgres from backup; migrations are not auto-reverted ([PRODUCTION_DEPLOYMENT.md](../PRODUCTION_DEPLOYMENT.md)).

---

## Why API/worker updated but capture did not (historical)

1. Floating tags `pom-market-api:prod` / `pom-market-worker:prod`.
2. Capture on separate compose + supervisor, not redeployed with Coolify.
3. No digest pinning across hosts.

Do **not** use `pom-market-api:prod` or `pom-market-worker:prod` for new deploys.

---

## Build integrity (local)

```bash
./scripts/deploy/build-backend-image.sh
source .deploy/backend-image.env
./scripts/deploy/verify-backend-image.sh
```

- OCI: `org.opencontainers.image.revision`, `io.pommarket.git.sha`
- Manifest SHA256 for `pom-api`, `pom-worker`, `pom-clob-capture`
- `REQUIRE_GIT_SHA=1` on build host build-args fails invalid SHA

---

## Actions requiring explicit approval

| Action | Who |
|--------|-----|
| `docker push` to production registry | Operator |
| Coolify env / redeploy | Operator |
| Capture recreate / reconcile | Operator |
| Registry credential creation / rotation | Operator |
| Postgres restore on rollback | Operator |

Agents and CI may **build** and **verify** locally only unless explicitly authorized.

---

## Related

- [REGISTRY_AND_CI.md](REGISTRY_AND_CI.md) — GHCR, GitHub Actions, release identity
- [PRODUCTION_AGENT_RUNBOOK.md](PRODUCTION_AGENT_RUNBOOK.md) — operator/production agent phases, STOP criteria, rollback
- [COOLIFY.md](COOLIFY.md) — domains, secrets, health checks
- [CAPTURE_SUPERVISOR.md](../CAPTURE_SUPERVISOR.md) — supervisor API, HDD checks
- [CLOB_COOLIFY_STORAGE.md](CLOB_COOLIFY_STORAGE.md) — API read-only catalog mount on VPS