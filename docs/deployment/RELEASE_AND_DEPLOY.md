# Backend release and production deploy

Authoritative description of how a backend commit on `main` becomes a published image, and how a published image becomes the running production release. Other deployment docs link here for the trigger, identity, preflight and rollback rules.

## 1. Two workflows, two decisions

| Step | Workflow | Trigger | Result |
|------|----------|---------|--------|
| Build, test, publish | `.github/workflows/backend-image.yml` | every push to `main` (and `workflow_dispatch`) | image in GHCR + artifact `pom-backend-release-published-<run_id>` (kept 365 days) |
| Deploy | `.github/workflows/production-deploy.yml` | **`workflow_dispatch` only** | the published release runs in production |

Publishing never deploys. `backend-image.yml` has no deploy job and never opens an SSH connection. A deploy needs an operator to dispatch `production-deploy.yml` from `main` with:

| Input | Meaning |
|-------|---------|
| `release_run_id` | id of the `backend-image.yml` run whose **Publish to GHCR** job succeeded |
| `confirm_git_sha` | the full 40-character commit SHA of that release, typed again |
| `recreate_capture` | `true` only for an approved capture release (default `false`) |
| `reason` | free text, recorded in the job summary |

The deploy job also requires `vars.PRODUCTION_MANUAL_DEPLOY_ENABLED == 'true'`, runs in the `production-deploy` environment (configure **required reviewers** there so each run waits for an approval), and shares the `pom-market-production-deploy` concurrency group, so two deploys never overlap. On the host, the flock in `with-production-deploy-lock.sh` serializes manual and CI cutovers.

Before any SSH, the deploy job refuses unless:

1. the run is a `backend-image.yml` run and its **Publish to GHCR** job concluded `success`;
2. `verify-deploy-authorization.sh` passes: `confirm_git_sha` equals the release SHA in both `backend-image.env` and `release-manifest.json`, the manifest was published by that run, and the manifest is a complete **published** release (`REQUIRE_PUBLISHED=1`);
3. `assert-release-sha-on-main.sh` proves the commit is on `origin/main`.

**Keep `PRODUCTION_DEPLOY_ENABLED` unset or `false`.** Runs of `backend-image.yml` created before this split still contain the old automatic `deploy-production` job gated on that variable; GitHub "Re-run" executes the old job definition with the old scripts (no preflight). With the variable off, such a re-run skips its deploy job. The new workflow uses its own variable, `PRODUCTION_MANUAL_DEPLOY_ENABLED`.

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

`release-manifest.json` (`pom-market-release-manifest/v1`) also holds the executable sha256 of `pom-api`, `pom-worker`, `pom-historical-replay-worker`, `pom-clob-capture`, the CI run that published it (`ci.workflow_run_id`), and a `components` map:

| Component | Artifact | Changed by a deploy |
|-----------|----------|---------------------|
| migrate, api, worker, historical-replay-worker | this release's backend image | yes, always |
| clob-capture | this release's backend image | only with `recreate_capture=true`; otherwise it keeps its own running image and the cutover proves it was not touched |
| capture supervisor | host binary (`pom-capture-supervisor`) | no |
| admin, user | separate frontend images | no |

A difference between the backend release and the running capture image is therefore expected after a backend-only deploy; `capture-v2-preflight.sh` reports it.

### Tag immutability

`push-backend-image.sh` reads the registry before pushing `<repo>:<sha12>`:

- tag absent → push;
- tag present with the same image config → no push (idempotent re-publish);
- tag present with a different config → **refused** (a rebuild of the same commit is not byte-identical; re-publish the original artifact with `workflow_dispatch` `publish_registry=true`, `publish_only=true`, `prior_run_id=<run>`);
- registry unreadable (auth, network) → **refused** (fail closed).

## 3. Cutover on the host

`ci-ssh-production-deploy.sh` copies the release files and the deploy scripts to the host and runs, under the deploy flock, `production-deploy-entry.sh` → `verify-deployment-handoff.sh` → `sync-production-deploy-root.sh` → `production-remote-cutover.sh`.

### Controls the host cannot change

`$HOME/.config/pommarket/production-cutover.env` may set host defaults (`COOLIFY_APP_UUID`, `COMPOSE_PROJECT_NAME`, health URLs, …). It can **not** set `RECREATE_CAPTURE`, `SKIP_BACKUP` or `SKIP_MIGRATE`: a value there is ignored with a `WARN` line. It also cannot replace the release paths the caller passed (`BACKEND_IMAGE_ENV`, `POM_DEPLOY_ROOT`, `EXPECTED_GIT_SHA_FULL`, `RELEASE_MANIFEST`). Before this rule, a `RECREATE_CAPTURE=1` in that file recreated capture on every deploy, including the 2026-12-12 deploys (03:24Z failed at the capture step after api/worker were already replaced; 08:53Z succeeded but restarted capture recording for about 10 s).

### Preflight: nothing running changes until all of it passes

1. Release identity: full SHA, published registry repository and manifest digest, config digest ≠ manifest digest, alias = config digest, no mutable tag (`latest`, `prod`, …); the manifest matches the env file; deploy root `HEAD` = release SHA.
2. Coolify compose: when `COOLIFY_APP_UUID` is set, its `docker-compose.yaml` and `.env` are copied into the snapshot (read-only for Coolify), and `coolify-env-sync.sh check` proves the Coolify API answers for that application with the host's token (§6). When `COOLIFY_APP_UUID` is not set but the target compose project carries the `coolify.managed=true` label, the deploy is refused.
3. Required environment, names only (`check-production-env.sh` with `production-required-env.list`), in the env file the backend containers are created from. See §5.
4. Compose model: `docker compose config` with the release's `POM_*` exported (no file written) must contain migrate, api, worker, historical-replay-worker, each with exactly `POM_BACKEND_IMAGE`.
5. Capture, only when `RECREATE_CAPTURE=1`: capture compose config and `capture-v2-preflight.sh` (HDD, budget, store directory).
6. PostgreSQL: container found, `pg_isready`, database size known and the snapshot disk has at least that much free space.
7. Image: pull `repo@<manifest digest>`, tag it as `POM_BACKEND_IMAGE`, and prove its config digest equals `POM_BACKEND_IMAGE_CONFIG_DIGEST`.

A failure here prints `FAILED in phase preflight; no running service was changed, the current release keeps running` and leaves every env file untouched.

### Apply

1. Merge `POM_*` into the repo `.env`, the Coolify env copy and the supervisor env file.
2. Backup: `pg_dump -Fc` into the snapshot, then `pg_restore -l` to prove it is readable.
3. Migrate (one-shot `migrate` service).
4. Recreate api, worker, historical-replay-worker: `up -d --no-deps --no-build --pull never`, one service at a time, with bounded recovery for stale compose references.
5. Capture: recreate only when `RECREATE_CAPTURE=1` (same flags, repo `.env`, as the supervisor uses); otherwise prove its container id and image did not change.
6. `post-deploy-verify.sh`: fleet config digest, API/worker/replay/postgres/admin/user health, capture catalog mount read-only; capture digest only when capture was recreated.
7. Coolify mode only: `coolify-env-sync.sh apply` writes the seven release `POM_*` keys into Coolify's stored application env (`PATCH /api/v1/applications/{uuid}/envs/bulk`) and reads them back. A failure here ends the deploy as `failed` in phase `coolify-env-sync` with `running_services_changed: true`: the backend runs the release and passed verification, so **do not roll back**; fix Coolify's env first and do not press Deploy/Redeploy in Coolify until it holds the release.

### Result record

Every cutover that passes the identity check writes `~/pom-deploy-snapshots/<UTC time>/deployment-result.json` (`pom-market-deployment-result/v1`): `status` (`success`/`failed`), `phase` reached (`preflight`, `apply-env`, `backup`, `migrate`, `recreate-backend`, `capture`, `verify`, `coolify-env-sync`, `done`), `running_services_changed`, `coolify_env_synced` (`yes`, `failed`, `not_applicable`), the release identity, the containers and images before the deploy, and the backup path. The snapshot also keeps `backend-image.env` and `release-manifest.json` (identity only, no credentials) for rollback.

## 4. Rollback

Rollback is a normal deploy of an older **published** release, by its manifest digest:

1. Find the previous good release: the `deployment-result.json` / `release.txt` of the last successful snapshot, or the `backend-image.yml` run that published it.
2. Check the schema first. Migrations only move forward. If the newer release applied a migration that the older binary does not accept, apply the documented rollback SQL for that migration first (for example `docs/deployment/0073_gdsm_selection_decisions_retention_rollback.sql` for 0073), or restore the snapshot's `pommarket.dump`. That is an owner decision; the deploy never downgrades a schema.
3. Dispatch `production-deploy.yml` with `release_run_id=<older run>`, `confirm_git_sha=<older full SHA>`, `recreate_capture=false`, and a reason. The same preflight runs; the host pulls the older manifest digest and verifies its config digest.
4. Confirm `deployment-result.json` says `success` and the fleet digest equals the older config digest.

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

Check a host without changing anything (prints present / missing only):

```bash
bash scripts/deploy/check-production-env.sh --with-release <env file of the backend containers> [supervisor env file]
```

The supervisor's systemd unit reads `/etc/pommarket/capture-supervisor.env`; the cutover merges `POM_*` into `$CAPTURE_SUPERVISOR_ENV` (default `~/.config/pommarket/capture-supervisor.env`). Set `CAPTURE_SUPERVISOR_ENV` in the host cutover env when the supervisor uses another file. The supervisor also falls back to `POM_BACKEND_IMAGE` from the repo `.env`.

## 6. Coolify

- `docker-compose.prod.yml` and `docker-compose.capture.yml` have **no `build:`** on backend services and set `pull_policy: never`. Coolify (or anyone running `docker compose up`/`build`) cannot produce a different backend image or pull a tag; a missing image fails loudly.
- `validate-backend-image-compose.sh` (run in CI) fails if `build:` returns or `pull_policy` is not `never` on migrate, api, worker, historical-replay-worker, clob-capture.
- Production backend services are recreated only by the cutover, with `--no-deps --no-build --pull never`. Do not use Coolify "Deploy"/"Redeploy" for the backend, and keep Coolify Git auto-deploy and webhooks off for this application. `ci-ssh-production-deploy.sh` never calls `COOLIFY_DEPLOY_WEBHOOK_URL`.
- admin and user still have `build:` and floating `pom-market-*:prod` tags; they are not part of the backend release and a backend deploy does not change them.
- **Coolify's stored env is the source of `POM_BACKEND_IMAGE` for any Coolify Deploy.** Coolify regenerates the application's `.env` from its own database on every Deploy/Redeploy. Until 2026-12-13 the cutover changed only a copy, so a Coolify Deploy (for example to rebuild admin/user) would have recreated api/worker/historical-replay-worker on the previous image, which is still on the host. The cutover now writes the release keys through the Coolify API after verification (`scripts/deploy/coolify-env-sync.sh`).
- Host prerequisites for Coolify mode, in `$HOME/.config/pommarket/production-cutover.env` (names only; values are host configuration, never in Git):

  | Name | Value |
  |------|-------|
  | `COOLIFY_APP_UUID` | the Coolify application of the production compose project |
  | `COOLIFY_API_URL` | Coolify base URL reachable from the host, e.g. `http://127.0.0.1:8000` (no `/api/v1`) |
  | `COOLIFY_API_TOKEN_FILE` | path of a file that holds only a Coolify API token with write access, owned by the deploy user, mode `0600` |

  The token is created by the owner in Coolify → Keys & Tokens → API tokens and written to that file directly on the host. It is passed to curl on stdin and never printed. Check without changing anything: `COOLIFY_APP_UUID=… COOLIFY_API_URL=… COOLIFY_API_TOKEN_FILE=… bash scripts/deploy/coolify-env-sync.sh check <backend-image.env>`.
- `docker-compose.coolify.yml` (staging) is unchanged.
