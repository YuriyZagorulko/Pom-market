# Production release and deploy

Authoritative description of how a commit on `main` becomes one published release, and how that release becomes **every** running production component: migrate, api, worker, historical-replay-worker, clob-capture (Capture V2), the host capture supervisor, and the admin and user frontends. Other deployment docs link here for the trigger, identity, preflight and rollback rules.

## 1. Two workflows: publish, then deploy

| Step | Workflow | Trigger | Result |
|------|----------|---------|--------|
| Build, test, publish | `.github/workflows/backend-image.yml` | every push to `main` (and `workflow_dispatch`) | backend, admin and user images in GHCR + artifact `pom-backend-release-published-<run_id>` (workflow asks 365 days; GitHub keeps it **90 days**, the public-repository maximum) |
| Deploy | `.github/workflows/production-deploy.yml` | `workflow_run` after **Backend image** (automatic), or `workflow_dispatch` (manual) | the published release runs in production |

`backend-image.yml` itself has no deploy job and never opens an SSH connection. The deploy workflow has two ways in. Both run the same checks and the same host cutover.

### Automatic deploy (normal releases)

When a **Backend image** run completes, `production-deploy.yml` starts. Its job runs only if every condition holds:

- `vars.PRODUCTION_AUTO_DEPLOY_ENABLED == 'true'`. This is the switch; `false` or unset means manual deploys only;
- the run was a `push` to `main` of this repository, made by `.github/workflows/backend-image.yml`, and concluded `success`;
- the API confirms the run is workflow id `440216163` (`backend-image.yml`) of this repository on `main`: a `push` of exactly that SHA, concluded `success`, with exactly one successful **Publish to GHCR** job (`check-release-run.py`);
- `resolve-deploy-request.sh` finds that the run's commit is still the tip of `origin/main`;
- on the host, under the deploy lock, the order rule passes (below): the commit is still the tip of `main` (`git ls-remote` from the deploy root), its push is not older than the last automatic deploy, and no manual deploy was started after that push.

A release overtaken by a newer push is skipped, and so is an old run started again with "Re-run". The job ends green with a summary saying "skipped". Production never moves back to an older commit on its own. The newer push deploys itself, so several pushes in a row converge on the latest commit.

Every automatic deploy updates **every** component, capture and the capture supervisor included. There is no capture switch and no capture pin. It runs in the `production-deploy` environment, which has **no required reviewer**, so a green push to `main` reaches production without a click.

**Automatic deploy is the permanent mode.** `PRODUCTION_AUTO_DEPLOY_ENABLED` stays `true`. It is not switched off for a rollback or a release; the order rule and the separate queues handle those. Only the owner may switch it off, and an agent may not disable it or cancel an automatic run without the owner's explicit permission.

### Manual deploy (rollback and special operations)

An operator dispatches `production-deploy.yml` from `main` with:

| Input | Meaning |
|-------|---------|
| `release_run_id` | id of the `backend-image.yml` run whose **Publish to GHCR** job succeeded |
| `confirm_git_sha` | the full 40-character commit SHA of that release, typed again |
| `reason` | free text, recorded in the job summary |

A manual run requires `vars.PRODUCTION_MANUAL_DEPLOY_ENABLED == 'true'` and `github.ref == refs/heads/main`. Every manual run first runs the `manual-approval` job in the **`production-capture`** environment, which has a required reviewer and the branch policy `main`. That job holds no secrets and runs no repository code. The deploy job then runs, like every run, in `production-deploy` with its SSH secrets. It starts only after the approval job succeeded, and its first step fails a manual run without that approval. A manual deploy (a rollback is one) is therefore always approved by a person, and the SSH secrets exist once. It moves every component to the chosen release, exactly as an automatic deploy does.

### Checks on both paths

Before any SSH, the job refuses unless:

1. the run is a `backend-image.yml` run and its **Publish to GHCR** job concluded `success`;
2. `verify-deploy-authorization.sh` passes: the SHA equals the release SHA in both `backend-image.env` and `release-manifest.json`, the manifest was published by that run, and the manifest is a complete **published** release (`REQUIRE_PUBLISHED=1`);
3. `assert-release-sha-on-main.sh` proves the commit is on `origin/main`.

The host then pulls the backend, admin and user images by `repo@<registry manifest digest>` and refuses an image whose config digest or `org.opencontainers.image.revision` label differs from the release.

### Deploy queue

| Rule | How |
|------|-----|
| A running deploy is never cancelled | `cancel-in-progress: false`; nothing in the pipeline cancels runs |
| An automatic run never replaces a waiting manual run | two job-level groups: `pom-market-production-deploy-auto` and `pom-market-production-deploy-manual`. GitHub keeps one waiting run per group, and a newer one replaces it, but only within its own group |
| Waiting automatic runs collapse to the newest push | in the auto group a newer push replaces the waiting older run (shown as cancelled). That release was superseded anyway, and the newer push carries its commits |
| A later manual dispatch replaces a waiting earlier one | same rule in the manual group: the operator's latest request wins |
| Cutovers never overlap | the host flock (`with-production-deploy-lock.sh`, waits up to 2 h) serializes both groups and any operator shell |
| A rollback is not undone by an older release | deploy order rule (below) |
| A skipped job takes no place in a queue | the groups are on the job, not the workflow |

### Deploy order rule

`production-deploy-order-gate.sh` runs on the host under the flock, before the deploy root moves or anything else changes. State lives in `~/.local/state/pommarket/` (0600, identity only).

- **Manual deploy** (dispatch, or an operator shell without `DEPLOY_MODE`): records its start time in `last-manual-deploy`.
- **Automatic deploy**: carries its full SHA and the time of its push (the creation time of the Backend image run). The host skips it (exit 75, the job ends green, the summary says "skipped on host", production unchanged) when:
  - the push is not newer than the recorded manual deploy;
  - the push is older than the last automatic deploy (`last-automatic-deploy`); an equal time, a re-run of the same push, passes;
  - `git ls-remote origin refs/heads/main` from the deploy root names another commit: a newer push exists and deploys itself.

  After the checks pass, the gate records the push time and SHA in `last-automatic-deploy`.

An old workflow run can therefore never overwrite a newer release, and a rollback holds without switching anything off: automatic releases pushed before it are skipped. The next push to `main` after the rollback deploys normally, because pushing a fix is the decision to move forward.

To deploy a release that was skipped this way, dispatch it manually or push again. An unreadable state file, or a `main` that cannot be read, stops automatic deploys (fail closed) until the owner looks at it.

### Trust boundary

- The job runs only scripts from this repository's `main`: the checkout of the default branch, never code of the triggering run. The checkout keeps no token (`persist-credentials: false`). Permissions are `contents: read`, `actions: read`.
- The artifact is downloaded only from a run that `check-release-run.py` has confirmed. `verify-deploy-authorization.sh` then binds the artifact to that run id and SHA.
- `backend-image.env` is parsed, never sourced, on the runner: only `POM_*` keys with plain values are accepted.

**Keep `PRODUCTION_DEPLOY_ENABLED` unset or `false`.** Runs of `backend-image.yml` created before the split into two workflows still contain the old automatic `deploy-production` job gated on that variable. GitHub "Re-run" executes the old job definition with the old scripts, which have no preflight. With the variable off, such a re-run skips its deploy job. The new workflow uses its own variables, `PRODUCTION_AUTO_DEPLOY_ENABLED` and `PRODUCTION_MANUAL_DEPLOY_ENABLED`.

The published-release summary of every `backend-image.yml` run prints the exact `release_run_id` and `confirm_git_sha` to use.

## 2. Release identity

Every release carries these values in `.deploy/backend-image.env` and `.deploy/release-manifest.json`:

| Field | Example | Used for |
|-------|---------|----------|
| `POM_GIT_SHA_FULL` | 40 hex | source commit; deploy root must be checked out at it |
| `POM_GIT_SHA` | 12 hex | immutable image tag |
| `POM_BACKEND_IMAGE` | `ghcr.io/…/pom-market-backend:<sha12>` | the tag compose names |
| `POM_REGISTRY_IMAGE` | `ghcr.io/…/pom-market-backend` | repository |
| `POM_REGISTRY_MANIFEST_DIGEST` | `sha256:…` | **pull identity**: the host pulls `repo@<manifest digest>`, never a tag |
| `POM_BACKEND_IMAGE_CONFIG_DIGEST` | `sha256:…` | **fleet identity**: container `.Image`, supervisor `/status`, post-deploy fleet check |
| `POM_BACKEND_IMAGE_DIGEST` | = config digest | legacy alias; must equal the config digest |
| `POM_BUILD_TIME` | UTC timestamp | build time (also `image.built_at_label` from the image) |

The manifest digest and the config digest are different values and are never interchangeable. `verify-release-manifest.sh` refuses a manifest where they are equal, and a published release without a manifest digest.

`release-manifest.json` (`pom-market-release-manifest/v2`; v1 is refused) also holds the executable sha256 of `pom-api`, `pom-worker`, `pom-historical-replay-worker`, `pom-clob-capture` and `pom-capture-supervisor`, the CI run that published it (`ci.workflow_run_id`), the `frontends` block (admin and user: reference `repo:<sha12>`, registry repository, manifest and config digests), and a `components` map. Every component is `recreated_by_deploy: true`; `verify-release-manifest.sh` refuses a manifest that lacks one, adds an unknown one, or marks one as skipped.

| Component | Artifact | Changed by a deploy |
|-----------|----------|---------------------|
| migrate, api, worker, historical-replay-worker | the release backend image | yes, always |
| clob-capture | the release backend image (`POM_BACKEND_IMAGE`) | yes, always: the supervisor is stopped, capture is recreated with a graceful stop, the supervisor is started again |
| capture supervisor | `/usr/local/bin/pom-capture-supervisor` copied out of the release backend image to the host path of the systemd unit | yes, always; sha256 checked against the manifest |
| admin, user | `pom-market-admin` / `pom-market-user` images built by CI from the same commit | yes, always |

### No capture pin

`docker-compose.capture.yml` runs `${POM_BACKEND_IMAGE:?…}`, and the capture supervisor, `clob-capture-up.sh` and `capture-v2-preflight.sh` follow `POM_BACKEND_IMAGE` only. The old pin keys `POM_CAPTURE_IMAGE`, `POM_CAPTURE_IMAGE_CONFIG_DIGEST` and `POM_CAPTURE_REGISTRY_MANIFEST_DIGEST` are removed from the repo `.env` and the supervisor env by every cutover (the removed value is recorded as `stale_capture_pin` in `release.txt`). A supervisor of this release ignores a leftover pin and reports it on `/status` as `backend_image.stale_capture_pin_ignored`; its compose call sets both `POM_CAPTURE_IMAGE` and `POM_BACKEND_IMAGE` to the release, so even an older capture compose file starts the release. A supervisor restart, a capture crash or a host reboot therefore always starts the current release, never an older image. `/status` `backend_image.expected_image` names the image it starts.

A rollback is the only way back to an older image, and it is an explicit manual deploy (§4).

### Tag immutability

`push-backend-image.sh` reads the registry before pushing `<repo>:<sha12>`:

- tag absent → push;
- tag present with the same image config → no push (idempotent re-publish);
- tag present with a different config → **refused** (a rebuild of the same commit is not byte-identical; re-publish the original artifact with `workflow_dispatch` `publish_registry=true`, `publish_only=true`, `prior_run_id=<run>`);
- registry unreadable (auth, network) → **refused** (fail closed).

## 3. Cutover on the host

`ci-ssh-production-deploy.sh` copies the release files and the deploy scripts to the host and runs, under the deploy flock, `production-deploy-entry.sh` → `verify-deployment-handoff.sh` → `sync-production-deploy-root.sh` → `production-remote-cutover.sh`.

### Deploy transport and recovery

The SSH private key lives only in an ephemeral `ssh-agent` loaded from stdin (never a temp file). Every connection uses keepalives (`ServerAliveInterval=15`, `ServerAliveCountMax=8`, `TCPKeepAlive`). The host cutover runs under a small wrapper that writes `exit_code` and `finished`; if the CI connection is reset, the wrapper keeps running and the job reconnects and waits for that result instead of failing on one TCP connection. The remote staging directory is removed only after a confirmed success or skip; a failure keeps it for diagnosis. Image pulls run under a per-attempt `timeout` with bounded retries (`POM_PULL_ATTEMPTS`, default 4) after a registry DNS/TLS probe, so a stalled registry connection fails the preflight safely instead of hanging the deploy.

### Controls the host cannot change

`$HOME/.config/pommarket/production-cutover.env` may set host defaults (`COOLIFY_APP_UUID`, `COMPOSE_PROJECT_NAME`, health URLs, …). It can **not** set `SKIP_BACKUP`, `SKIP_MIGRATE`, `DEPLOY_MODE` or `DEPLOY_ORDER_AT`: a value there is ignored with a `WARN` line. It also cannot replace the release paths the caller passed (`BACKEND_IMAGE_ENV`, `POM_DEPLOY_ROOT`, `EXPECTED_GIT_SHA_FULL`, `RELEASE_MANIFEST`). `RECREATE_CAPTURE` no longer exists; a leftover value anywhere is ignored with a warning.

### Preflight: nothing running changes until all of it passes

1. Release identity: full SHA, published registry repository and manifest digest, config digest ≠ manifest digest, alias = config digest, backend tag = `<sha12>`, admin and user references `repo:<sha12>` with their digests, no mutable tag (`latest`, `prod`, …); the manifest (v2, all components) matches the env file; deploy root `HEAD` = release SHA.
2. Coolify compose: when `COOLIFY_APP_UUID` is set, its `docker-compose.yaml` and `.env` are copied into the snapshot (read-only for Coolify), and `coolify-env-sync.sh check` plus `coolify-compose-sync.sh check` prove the Coolify API answers for that application with the host's token (§6). When `COOLIFY_APP_UUID` is not set but the target compose project carries the `coolify.managed=true` label, the deploy is refused. The copied compose is patched before use: `build:` blocks are removed, admin/user images become `${POM_ADMIN_IMAGE}`/`${POM_USER_IMAGE}`, and `pull_policy: never` is added; a legacy `pom-market-<app>:prod` is still accepted and tagged for an old file. Any other image is refused.
3. Required environment, names only (`check-production-env.sh` with `production-required-env.list`), in the env file the backend containers are created from. See §5.
4. Compose model: `docker compose config` with the release's `POM_*` exported (no file written) must contain migrate, api, worker, historical-replay-worker, each with exactly `POM_BACKEND_IMAGE`.
5. PostgreSQL: container found, `pg_isready`, database size known and the snapshot disk has at least that much free space.
6. Images: probe the registry (DNS + `https://<registry>/v2/`), then pull the backend, admin and user images by `repo@<manifest digest>` with a per-attempt timeout and bounded retries, tag them, and prove each config digest and revision label equals the release.
7. Capture (`capture-release-lib.sh`): capture compose resolves to the release image; `capture-v2-preflight.sh` (HDD, budget, store directory); the supervisor unit's `ExecStart` is the expected host path; the release supervisor binary is copied out of the release image into the snapshot, its sha256 equals the manifest and `ldd` finds every library; the running supervisor answers `/health` and `/status` with capture desired `running`.

A failure here prints `FAILED in phase preflight; no running service was changed, the current release keeps running`, writes `status: failed`, and leaves every env file untouched.

After verification, `coolify-domain-sync.sh` adds `POM_MARKET_DOMAIN` (production: `market.pomvix.com`) to the user service domains; a failure there is `degraded` — the release is already running and verified — never a rollback. The cutover runs a **patched copy** of the Coolify application compose (every `build:` removed, admin/user `${POM_ADMIN_IMAGE}`/`${POM_USER_IMAGE}`, `pull_policy: never`). The Coolify API does **not** accept `docker_compose_raw` (its PATCH allow-list covers domains and settings only), so the stored compose is not written by the deploy: Coolify auto-deploy stays off, and the stored raw is updated after verification through the application model (`coolify-compose-sync.sh apply`, tinker with backup and read-back) or the owner UI. That keeps a later manual Coolify Deploy from rebuilding or starting an older frontend.

### Apply

1. Merge `POM_*` into the repo `.env`, the Coolify env copy and the supervisor env file; remove the old capture pin keys.
2. Backup: `pg_dump -Fc` into the snapshot, then `pg_restore -l` to prove it is readable.
3. Migrate (one-shot `migrate` service).
4. Recreate api, worker, historical-replay-worker: `up -d --no-deps --no-build --pull never`, one service at a time, with bounded recovery for stale compose references.
5. Capture: install the release supervisor atomically (the previous binary is kept as `.prev` and in the snapshot), `systemctl --user stop pom-capture-supervisor`, recreate `clob-capture` with the same flags and repo `.env` the supervisor uses (graceful SIGTERM; Capture V2 seals and keeps its data on the HDD), start the supervisor, and wait (up to `CAPTURE_SUPERVISOR_WAIT_SEC`, 180 s) until `/status` reports capture running on the release with no `digest_mismatch`. If the recreate fails, the supervisor is started again before the deploy fails.
6. Frontends: when Coolify's compose still names `pom-market-<app>:prod`, the release image is also tagged with that name; admin and user are recreated with `--no-deps --no-build --pull never`.
7. Verify: `post-deploy-verify.sh` (HTTP and health, fleet config digest including capture) and `verify-release-components.py`, which prints the component table (below) and fails on any mismatch.
8. Coolify mode only: `coolify-env-sync.sh apply` writes the release `POM_*` keys (backend and frontend images) into Coolify's stored application env (`PATCH /api/v1/applications/{uuid}/envs/bulk`) and reads them back. A failure here ends the deploy as `degraded` in phase `coolify-env-sync`: every component runs the release and passed verification, so **do not roll back**; fix Coolify's env first and do not press Deploy/Redeploy in Coolify until it holds the release.

### Component table

`verify-release-components.py` checks the **running** containers and processes, not the compose files, and retries for up to 4 minutes:

| Component | Expected commit | Expected digest | Actual commit | Actual digest | Health |
|-----------|-----------------|-----------------|---------------|---------------|--------|

- containers (api, worker, historical-replay-worker, clob-capture, admin, user): exactly one running container per service, its `.Image` is the release digest, its revision label is the release SHA, and its health check passes. Containers are looked up by service **name** at verification time, so a supervised capture container recreated during verification is still the current one;
- migrate: the one-shot container ran the release image; when the cutover did not retain it, the row is accepted with a note (the cutover fails the deploy unless migrate exited 0; `SKIP_MIGRATE` makes it informational);
- capture supervisor: the systemd `MainPID` executable and the installed binary have the release sha256, `/health` is ok, `/status` expects the release image, runs it, has capture desired `running`, reports no `digest_mismatch`, and its `capture.recorder.state` is `running` with a heartbeat younger than `CAPTURE_HEARTBEAT_MAX_MS` (180 s default). A recorder stuck in `starting`/`error` fails the deploy even when its container is up;
- `CONFIRM_LIVE_TRADING` on api and worker is exactly `false`.

The table is written to `components.md` and `components.json` in the snapshot, into `deployment-result.json`, and into the job summary.

### Result record

Every cutover that passes the identity check writes `~/pom-deploy-snapshots/<UTC time>/deployment-result.json` (`pom-market-deployment-result/v2`):

- `status`:
  - `success`: every component verified;
  - `failed`: stopped before any running service changed;
  - `degraded`: stopped after a running service changed. It is never reported as success, and there is no automatic rollback.
- `phase` reached: `preflight`, `apply-env`, `backup`, `migrate`, `recreate-backend`, `capture`, `frontends`, `verify`, `coolify-env-sync` or `done`.
- `running_services_changed` and `coolify_env_synced` (`yes`, `failed` or `not_applicable`).
- The release identity, including `frontend_images`.
- The containers and images before the deploy.
- `components`, the table above.
- The backup path.

The snapshot also keeps `backend-image.env`, `release-manifest.json` (identity only, no credentials) and the previous supervisor binary, for rollback. The cutover exits non-zero unless the status is `success`, so the deploy job fails too.

## 4. Rollback

Rollback is a normal deploy of an older **published** release, by its manifest digest:

1. Find the previous good release: the `deployment-result.json` / `release.txt` of the last successful snapshot, or the `backend-image.yml` run that published it.
2. Check the schema first. Migrations only move forward. If the newer release applied a migration that the older binary does not accept, apply the documented rollback SQL for that migration first (newest first: `docs/deployment/0081_gdsm_state_parts_rollback.sql`, which folds per-market GDSM state back into one document and must run with API, worker and replay worker stopped; `0075_capture_supervisor_restart_rollback.sql`, `0074_clob_capture_health_insert_rollback.sql`, `0073_gdsm_selection_decisions_retention_rollback.sql`, `0072_trading_lifecycle_rollback.sql`), or restore the snapshot's `pommarket.dump`. That is an owner decision; the deploy never downgrades a schema.
3. Dispatch `production-deploy.yml` with `release_run_id=<older run>`, `confirm_git_sha=<older full SHA>`, and a reason, and approve it in `production-capture`. The same preflight runs; every component, capture and the supervisor included, moves to the older release by its digests.
4. Confirm `deployment-result.json` says `success` and the component table shows the older commit everywhere.

Automatic deploy stays on. Automatic releases pushed before the rollback started are skipped on the host (deploy order rule). The next push to `main` deploys the fixed commit.

The published artifact is kept 90 days. For an older release, run `production-deploy-entry.sh` on the host under the lock with the `backend-image.env` and `release-manifest.json` kept in that release's snapshot (see [DEPLOYMENT_RELIABILITY.md](DEPLOYMENT_RELIABILITY.md)); such a run counts as manual.

A rollback needs the older release to be a v2 manifest (published after the unified deploy). An older v1 release cannot be deployed by this pipeline: deploy a newer fix instead, or restore by hand with the owner.

Do not roll back with Coolify "Redeploy", `docker compose build`, a floating tag, or `--force-recreate` of the whole project.

## 5. Production environment inventory (names only)

Checked on every deploy against the env file of the backend containers (`scripts/deploy/production-required-env.list`):

| Name | Rule | Why |
|------|------|-----|
| `MIGRATION_DATABASE_URL`, `APP_DATABASE_URL`, `WORKER_DATABASE_URL` | required | `backend/src/config.rs` refuses to start without them |
| `POSTGRES_PASSWORD` | required | compose interpolation of the postgres service |
| `JWT_SECRET`, `ENCRYPTION_MASTER_KEY` | required | `config.rs` required |
| `CAPTURE_SUPERVISOR_URL`, `CAPTURE_SUPERVISOR_TOKEN` | required | without both the API reports capture controls as "not configured" |
| `CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS` | integer ≥ 600 | capture start/stop/recreate calls take minutes; the code default is 120 |
| `POM_BACKEND_IMAGE`, `POM_BACKEND_IMAGE_CONFIG_DIGEST`, `POM_BACKEND_IMAGE_DIGEST`, `POM_REGISTRY_IMAGE`, `POM_REGISTRY_MANIFEST_DIGEST`, `POM_GIT_SHA`, `POM_GIT_SHA_FULL` | written by the deploy | release identity (`--with-release` checks them on a running host) |
| `POM_ADMIN_IMAGE`, `POM_ADMIN_REGISTRY_IMAGE`, `POM_ADMIN_IMAGE_CONFIG_DIGEST`, `POM_ADMIN_REGISTRY_MANIFEST_DIGEST`, and the same four `POM_USER_*` | written by the deploy | frontend release identity; `docker-compose.prod.yml` refuses to start admin/user without them |

Check a host without changing anything (prints present / missing only):

```bash
bash scripts/deploy/check-production-env.sh --with-release <env file of the backend containers> [supervisor env file]
```

The supervisor's systemd unit reads `/etc/pommarket/capture-supervisor.env`; the cutover merges `POM_*` into `$CAPTURE_SUPERVISOR_ENV` (default `~/.config/pommarket/capture-supervisor.env`) and removes the old capture pin keys there. Set `CAPTURE_SUPERVISOR_ENV` in the host cutover env when the supervisor uses another file. The supervisor reads `POM_BACKEND_IMAGE` from the repo `.env` first, then its process env. The cutover installs the binary at `CAPTURE_SUPERVISOR_BIN` (default `~/.local/bin/pom-capture-supervisor`, the unit's `ExecStart`).

## 6. Coolify

- `docker-compose.prod.yml` and `docker-compose.capture.yml` have **no `build:`** on any service and set `pull_policy: never`. Coolify (or anyone running `docker compose up`/`build`) cannot produce a different image or pull a tag; a missing image fails loudly.
- `validate-backend-image-compose.sh` (run in CI) fails if `build:` returns, `pull_policy` is not `never`, or the image is not the release variable on migrate, api, worker, historical-replay-worker, clob-capture, admin and user.
- Production services are recreated only by the cutover, with `--no-deps --no-build --pull never`. Do not use Coolify "Deploy"/"Redeploy" for this application, and keep Coolify Git auto-deploy and webhooks off for it. `ci-ssh-production-deploy.sh` never calls `COOLIFY_DEPLOY_WEBHOOK_URL`.
- admin and user are built by CI (`frontend-images` job) from the release commit and pushed as `ghcr.io/<owner>/pom-market-admin:<sha12>` and `pom-market-user:<sha12>`. Until Coolify's stored compose is replaced by this repository's, it may still name `pom-market-<app>:prod`; the cutover then tags the release image with that name too, so either compose starts the release.
- **Coolify's stored env is the source of the `POM_*` images for any Coolify Deploy.** Coolify regenerates the application's `.env` from its own database on every Deploy/Redeploy. The cutover writes the release keys (backend and frontends) through the Coolify API after verification (`scripts/deploy/coolify-env-sync.sh`).
- Host prerequisites for Coolify mode, in `$HOME/.config/pommarket/production-cutover.env` (names only; values are host configuration, never in Git):

  | Name | Value |
  |------|-------|
  | `COOLIFY_APP_UUID` | the Coolify application of the production compose project |
  | `COOLIFY_API_URL` | Coolify base URL reachable from the host, e.g. `http://127.0.0.1:8000` (no `/api/v1`) |
  | `COOLIFY_API_TOKEN_FILE` | path of a file that holds only a Coolify API token with write access, owned by the deploy user, mode `0600` |

  The token is created by the owner in Coolify → Keys & Tokens → API tokens and written to that file directly on the host. It is passed to curl on stdin and never printed. Check without changing anything: `COOLIFY_APP_UUID=… COOLIFY_API_URL=… COOLIFY_API_TOKEN_FILE=… bash scripts/deploy/coolify-env-sync.sh check <backend-image.env>`.
- `docker-compose.coolify.yml` (staging) is unchanged.

## 7. GHCR packages must be pullable by the host

The production host has no registry login. Every release image is pulled anonymously, so the GHCR packages `pom-market-backend`, `pom-market-admin` and `pom-market-user` must be **public**. Publish ends with `check-anonymous-pull.sh` for all three digests. When a new package is created private (the first publish of admin and user), that step fails with the package name; the owner sets the package visibility to public in GitHub → Packages → Package settings and re-runs the failed jobs. Nothing is deployed until the check passes.

## 8. Settings

- Environments: `production-deploy` (branch policy `main`, SSH secrets, no reviewer) and `production-capture` (required reviewer, branch policy `main`, no secrets; approves every manual deploy).
- Variables: `PRODUCTION_AUTO_DEPLOY_ENABLED=true` (permanent), `PRODUCTION_MANUAL_DEPLOY_ENABLED=true`, `PRODUCTION_DEPLOY_ENABLED=false`.
- Ruleset on `main`: block force-push and deletion.

