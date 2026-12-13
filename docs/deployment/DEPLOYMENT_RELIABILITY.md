# Production deployment reliability

**Owner:** GitHub Actions is the **authoritative** backend release and cutover orchestrator: `backend-image.yml` builds and publishes on every `main` push; `production-deploy.yml` deploys a published release only when an operator dispatches it with the confirmed SHA (and `PRODUCTION_MANUAL_DEPLOY_ENABLED=true`). See [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md). Coolify hosts compose projects, volumes, and routing; it must **not** independently rebuild or redeploy migrate/api/worker from Git when a qualified GHCR image exists.

## Layers of serialization

| Layer | Mechanism | Scope |
|-------|-----------|--------|
| GitHub Actions | `concurrency.group: pom-market-production-deploy`, `cancel-in-progress: false` | Only job **Deploy production** — build/publish jobs are not blocked |
| VPS host | `with-production-deploy-lock.sh` → exclusive `flock` on FD **9** | Entire deploy chain from handoff verify through post-deploy |

GitHub concurrency does **not** stop a manual SSH cutover or a misconfigured Coolify auto-deploy. The host lock is required.

### Host lock behavior (FD 9 ownership)

- Lock directory: `/run/lock/pommarket` (override: `POM_PRODUCTION_DEPLOY_LOCK_DIR`).
- Lock file: `production-deploy.lock`; advisory state file: `production-deploy.state` (pid + timestamp — **informational only**, not proof of ownership).
- **Operator setup (production rollout):** install `deploy/systemd/pommarket-deploy.conf` via systemd-tmpfiles:

  ```text
  d /run/lock/pommarket 2775 root docker - -
  ```

  Until tmpfiles is installed:  
  `sudo mkdir -p /run/lock/pommarket && sudo chgrp docker /run/lock/pommarket && sudo chmod 2775 /run/lock/pommarket`

- `with-production-deploy-lock.sh` opens FD 9, acquires `flock`, then **`exec`** the deployment entrypoint (FD 9 is inherited; released when the entry process exits).
- `production-deploy-entry.sh` and direct invocation of `production-remote-cutover.sh` call `pom_deploy_lock_assert_held` (FD 9 + busy lock file + `flock -n` on FD 9). **No** cookie, **no** `POM_DEPLOY_LOCK_HELD`, **no** `kill -0` on a stale PID.
- Wait up to `POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC` (default **7200** s), then fail.

### Staging isolation (per deployment run)

- CI uses **unique** host paths: `/tmp/pom-backend-release-<DEPLOY_RUN_ID>` where `DEPLOY_RUN_ID` is `GITHUB_RUN_ID` or `manual-<pid>-<timestamp>`.
- Each run ships its own `backend-image.env`, `release-manifest.json`, and `deploy-bin/` copies under that directory.
- `verify-deployment-handoff.sh` runs **before** `git fetch` / checkout or compose changes.
- After SSH completes, CI removes the staging directory unless `POM_DEPLOY_STAGING_KEEP=1`.

### When deployment is blocked on the lock

1. Confirm no legitimate cutover is running (deployment logs, `production-deploy-entry` / `production-remote-cutover` processes).
2. The exclusive lock is held by a live process FD; if the holder was **SIGKILL**'d, the kernel releases `flock` — retry deployment. The state file may still list an old PID; ignore it for ownership decisions.
3. Do **not** delete the compose project or run `docker system prune`.
4. After the holder exits, retry deployment.

## Deployment lifecycle

```text
GitHub Actions (build + manifest)
  → ci-ssh-production-deploy.sh
    → scp to /tmp/pom-backend-release-<run_id>/
    → SSH: with-production-deploy-lock.sh exec production-deploy-entry.sh
         → pom_deploy_lock_assert_held
         → verify-deployment-handoff.sh (EXPECTED_SHA vs env + manifest)
         → sync-production-deploy-root.sh (git fetch/checkout under lock)
         → production_remote_cutover_main (pull image, migrate, api, worker, capture)
         → post-deploy-verify.sh
  → remote staging cleanup (unless KEEP)
```

| Path | Lock |
|------|------|
| `ci-ssh-production-deploy.sh` | `exec` → `with-production-deploy-lock.sh` → `production-deploy-entry.sh` |
| `ci-remote-locked-cutover.sh` | Legacy wrapper: same `exec` entry + lock |
| `production-remote-cutover.sh` | **Direct run:** requires FD 9 lock; normal path is `production-deploy-entry.sh` |

Do **not** run `production-remote-cutover.sh` without `with-production-deploy-lock.sh exec`.

## Immutable release identity

1. CI publishes `backend-image.env` + `release-manifest.json` with `POM_GIT_SHA_FULL` and `POM_BACKEND_IMAGE_CONFIG_DIGEST`.
2. SSH sets `EXPECTED_GIT_SHA_FULL` from the same release as the staged env file.
3. `verify-deployment-handoff.sh` rejects env/manifest/EXPECTED mismatches **before** git or Docker mutations.
4. `sync-production-deploy-root.sh` verifies `git rev-parse HEAD` matches the release SHA after checkout.
5. Cutover pulls by registry manifest / tag and verifies OCI **config digest** before recreating services.
6. `verify-backend-fleet-digest.sh` ensures api/worker/capture share the expected config digest after deploy.

All `git fetch` / `checkout` runs **only** inside `sync-production-deploy-root.sh` under the host lock. CI ships current scripts in per-run `deploy-bin/` so the host does not depend on an outdated checkout for lock/handoff logic.

## Docker Compose recovery (api / worker)

Implemented in `scripts/deploy/compose-backend-recovery.sh`:

- Recreate **api**, then **worker** (never in one combined `up` that races Coolify stale IDs).
- Before each attempt, log current `compose ps -q` container id.
- On **`No such container`** only: `compose rm -sf <service>` + one `--force-recreate` retry (bounded by `POM_COMPOSE_BACKEND_RECOVERY_MAX_ATTEMPTS`, default **2**).
- Other errors fail immediately (no `rm`, no global cleanup).
- After `up`, require `docker inspect` **running** state for that service.

`run_migrate_with_recovery` and `recreate_compose_service compose_capture clob-capture` use the same stale-ID rules. Recovery does not remove postgres, admin, or user.

If `compose up` returns 0 but the service is not **running**, deployment **fails** (no partial success).

## Post-deploy verification

`scripts/deploy/post-deploy-verify.sh` runs after compose recreation (cutover fails if verify fails):

| Check | Method |
|-------|--------|
| Fleet image digest | `verify-backend-fleet-digest.sh` |
| API | HTTP `API_HEALTH_URL` (retries) |
| Worker | Compose container healthy/running (retries) |
| PostgreSQL | `pg_isready` in postgres container |
| Admin / User | Compose health **and** required HTTP `ADMIN_HEALTH_URL` / `USER_HEALTH_URL` |
| Worker capture HDD | Bind mount `/data/market_capture` must be **read-only** |
| Capture supervisor | Optional digest check via `CAPTURE_SUPERVISOR_*` |

Missing required health URLs or impossible checks → **FAILED** deployment.

Tune waits: `POST_DEPLOY_VERIFY_ATTEMPTS` (default 24), `POST_DEPLOY_VERIFY_INTERVAL_SEC` (default 10).

## Coolify interaction

| Risk | Mitigation |
|------|------------|
| Coolify **deploy on push** / webhook rebuilds backend from Git | Disable backend auto-build; use pinned `POM_*` digest — see [COOLIFY.md](COOLIFY.md) |
| `COOLIFY_DEPLOY_WEBHOOK_URL` after CI | **Not invoked** by `ci-ssh-production-deploy.sh` |
| Coolify-managed compose project name | Cutover uses `COOLIFY_APP_UUID` / `COMPOSE_PROJECT_NAME` |

**Not verifiable from the repo alone:** whether Coolify auto-deploy is disabled in the production UI. Operators must confirm before the first digest-based cutover.

## Operator checklist (first safe production deployment)

1. Install `deploy/systemd/pommarket-deploy.conf` on the VPS (reboot test: `/run/lock/pommarket` exists, mode `2775`, group `docker`).
2. Confirm deploy user is in group `docker` and can create files in `/run/lock/pommarket`.
3. Confirm Coolify is **not** auto-building migrate/api/worker on git push for the production compose project.
4. Set `PRODUCTION_MANUAL_DEPLOY_ENABLED=true` only when SSH secrets and `PRODUCTION_DEPLOY_ROOT` are correct. `PRODUCTION_AUTO_DEPLOY_ENABLED=true` is the permanent state (one-time switch: [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md) §7). Keep the legacy `PRODUCTION_DEPLOY_ENABLED` unset or `false`.
5. Ensure `API_HEALTH_URL`, `ADMIN_HEALTH_URL`, `USER_HEALTH_URL`, and `POM_COMPOSE_PROJECT` are set in host cutover env.
6. Run a workflow deploy; confirm single staging dir under `/tmp/pom-backend-release-<run_id>` and successful `post-deploy-verify`.

## Safe manual recovery

1. Download latest `pom-backend-release-published-*` artifact from GitHub Actions.
2. Stage on the host (unique directory per attempt):

```bash
RUN_ID="manual-$(date -u +%Y%m%dT%H%M%SZ)"
STAGE="/tmp/pom-backend-release-${RUN_ID}"
mkdir -p "$STAGE/deploy-bin"
cp backend-image.env release-manifest.json "$STAGE/"
cp scripts/deploy/{production-deploy-lock-lib.sh,flock-probe-free.sh,with-production-deploy-lock.sh,verify-deployment-handoff.sh,verify-release-manifest.sh,sync-production-deploy-root.sh,production-deploy-entry.sh,production-remote-cutover.sh,compose-backend-recovery.sh,post-deploy-verify.sh,resolve-image-config-digest.sh,verify-backend-fleet-digest.sh} "$STAGE/deploy-bin/"
chmod +x "$STAGE/deploy-bin/"*.sh
export EXPECTED_GIT_SHA_FULL=$(grep POM_GIT_SHA_FULL "$STAGE/backend-image.env" | cut -d= -f2-)
export POM_DEPLOY_ROOT=/path/to/Pom-market
export BACKEND_IMAGE_ENV="$STAGE/backend-image.env"
export POM_DEPLOY_STAGING_DIR="$STAGE"
export RELEASE_MANIFEST="$STAGE/release-manifest.json"
exec "$STAGE/deploy-bin/with-production-deploy-lock.sh" "$STAGE/deploy-bin/production-deploy-entry.sh"
```

3. If cutover fails, inspect snapshot under `~/pom-deploy-snapshots/` and **keep** the last good api/worker running — do not prune.

## Tests

```bash
bash scripts/deploy/test-production-deploy-reliability.sh
bash scripts/deploy/test-production-deploy-integration.sh
bash scripts/deploy/test-ci-ssh-port-gate.sh
bash scripts/deploy/test-validate-clob-gate.sh
```

## Related

- [REGISTRY_AND_CI.md](REGISTRY_AND_CI.md)
- [PRODUCTION_AGENT_RUNBOOK.md](PRODUCTION_AGENT_RUNBOOK.md)
- [.cursor/skills/pom-market/SKILL.md](../../.cursor/skills/pom-market/SKILL.md)