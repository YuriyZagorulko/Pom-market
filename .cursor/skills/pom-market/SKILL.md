---
name: pom-market
description: >-
  Canonical operating policy for POM Market: GitHub main as production source of truth,
  Git workflow, GitHub Actions CI/CD, immutable releases, Coolify boundaries,
  database and capture data safety, automatic recovery after reboot, production
  verification, agent role separation, and mandatory frontend lint/build validation for
  local coding. Read before any deploy, recovery, Git sync, CI workflow change, frontend
  changes, or production operations task.
---

# POM Market — Canonical Operating Policy

**Status:** Permanent policy for all agents (local coding, production operations, CI).

**Companion docs (detail, not duplicate here):**

| Topic | Doc |
|-------|-----|
| Registry, digest types, fleet checks | [docs/deployment/REGISTRY_AND_CI.md](../../../docs/deployment/REGISTRY_AND_CI.md) |
| Backend image + capture host | [docs/deployment/BACKEND_IMAGE.md](../../../docs/deployment/BACKEND_IMAGE.md) |
| Operator phases | [docs/deployment/PRODUCTION_AGENT_RUNBOOK.md](../../../docs/deployment/PRODUCTION_AGENT_RUNBOOK.md) |
| Coolify compose gate | [docs/deployment/COOLIFY.md](../../../docs/deployment/COOLIFY.md) |
| HDD / capture split | [docs/PRODUCTION_DEPLOYMENT.md](../../../docs/PRODUCTION_DEPLOYMENT.md) |
| Capture supervisor | [docs/CAPTURE_SUPERVISOR.md](../../../docs/CAPTURE_SUPERVISOR.md) |
| Domain: GDSM | [../gdsm/SKILL.md](../gdsm/SKILL.md) |
| Domain: Historical recording | [../historical-data-recording/SKILL.md](../historical-data-recording/SKILL.md) |

**Entry point for all agents:** [AGENTS.md](../../../AGENTS.md) — architecture, boundaries, and links to this skill.

---

## 1. Single source of truth: `origin/main`

- **`origin/main`** is the only canonical source of **production code and deployment configuration** stored in Git.
- Production must run artifacts **built from and identified with** an approved commit reachable from `origin/main`.
- The **local working tree** is development only — not a parallel production truth.

**Forbidden**

- Deploy from arbitrary local branches, uncommitted work, or unpushed commits.
- Edit production source on the server outside `git fetch` + qualified cutover from `main`.
- Competing **Coolify Git auto-build** for backend services (see §6).
- Manual production `docker build` / ad-hoc images outside the qualified pipeline.
- Mutable production tags (`latest`, `prod`, floating Coolify tags) as **source of truth**.

**Required release identity** (every production backend cutover)

- `POM_GIT_SHA_FULL` — full commit SHA.
- `POM_BACKEND_IMAGE` — immutable tag (typically `ghcr.io/.../pom-market-backend:<short-sha>`).
- `POM_BACKEND_IMAGE_CONFIG_DIGEST` — OCI **image config** digest (`docker image inspect --format '{{.Id}}'`), fleet + supervisor checks.
- `POM_REGISTRY_MANIFEST_DIGEST` — registry manifest for `docker pull repo@sha256:…`.
- `.deploy/release-manifest.json` — handoff between build, publish, deploy.

**Never** treat registry manifest digest and OCI config digest as interchangeable.

---

## 2. Safe Git workflow (before any push)

Applies whenever local and remote may differ or a push is planned.

1. `git fetch origin`
2. Inspect: `git status`, `git log --oneline --graph main origin/main -20`, `git rev-list --left-right --count main...origin/main`
3. Preserve uncommitted/untracked work (stash only if needed; prefer backup branch).
4. **Backup branch** before integration: `git branch backup/main-before-sync-$(date +%Y%m%d) HEAD`
5. Integrate safely: fast-forward if behind only; **merge** `origin/main` if diverged.
6. Run relevant tests for the change.
7. Review diff; commit with meaningful messages.
8. Push **normally** to `origin/main`.

**Forbidden:** `git push --force`, `git push --force-with-lease`, `git reset --hard`, discarding either side’s commits without explicit owner approval.

**Definition of done (production-affecting work):** not “compiles locally” — pushed commit → CI **qualified** → **deployed** (if deploy enabled) → **production verified** (§9). Do not push broken or untested changes to trigger CI.

**Agent default:** do not `commit` / `push` unless the user explicitly requests it (see AGENTS.md). When requested, follow this section first.

---

## 3. Mandatory development lifecycle

```text
Local changes → tests → commit → push to main → GitHub Actions build + publish → explicitly dispatched production deploy → verification
```

Agents must:

1. Inspect branch/state before editing.
2. Run appropriate checks (`cargo test`, targeted integration, scripts named in §9).
3. For **any frontend change**, run all checks in **§13** (lint, production build, targeted tests) before reporting the task complete.
4. Synchronize with `origin/main` before push.
5. Monitor the GitHub Actions run for the pushed SHA.
6. If deploy ran, confirm production state (digests, health) — not only green CI.

---

## 4. CI/CD orchestrator: GitHub Actions

**GitHub Actions** is the **authoritative production deployment orchestrator** for the unified backend release pipeline.

**Workflow:** `.github/workflows/backend-image.yml`

**Target pipeline states**

| State | Meaning |
|-------|---------|
| BUILDING | Docker/backend build in progress |
| QUALIFIED | `verify-backend-image`, manifest, compose validate passed |
| PUBLISHING | GHCR push |
| DEPLOYING | `ci-ssh-production-deploy.sh` → `with-production-deploy-lock.sh` exec `production-deploy-entry.sh` |
| VERIFYING | `post-deploy-verify.sh`, fleet digest |
| SUCCESS | All required jobs + verification passed |
| FAILED | Stop; keep last good release |
| BLOCKED | Missing secrets, deploy switch off (`PRODUCTION_AUTO_DEPLOY_ENABLED` / `PRODUCTION_MANUAL_DEPLOY_ENABLED`), `production-capture` approval, or manual gate |

Never report SUCCESS for a backend change that needs production until `production-deploy.yml` deployed its release (automatic run or dispatch) and it was verified. A green publish is not a deploy; an automatic run that resolved to "skipped" (superseded, switch off) is not a deploy either.

**Jobs (conceptual)**

1. `resolve-release-source` — immutable source SHA (`scripts/ci/resolve-release-source-sha.sh`); resolves `workflow_dispatch` `git_ref` or uses `github.sha`; fail closed if unresolvable.
2. `detect-gdsm-db-validation` — path detector on **`GDSM_VALIDATION_SOURCE_SHA`**; fails closed on errors.
3. `qualified-build` — `docker/backend.Dockerfile`, binary manifest; build SHA must match resolve output.
4. `gdsm-db-validation` — reusable GDSM tests at **`inputs.source_sha`** when `required=true` on **`main` push** or **`workflow_dispatch` publish** only (not on PR — PR uses `gdsm-selection-db.yml` once).
5. `publish-registry` — GHCR (`environment: registry-publish`); **blocked** when required GDSM validation failed, detector failed, or required validation was skipped unexpectedly.
6. Deploy is **not** in this workflow. `.github/workflows/production-deploy.yml` has two triggers.
   - **Automatic** (`workflow_run` after a successful **Backend image** push run on `main`, workflow id 440216163): needs `vars.PRODUCTION_AUTO_DEPLOY_ENABLED == 'true'`. It deploys only when the commit is still the tip of `main` (`resolve-deploy-request.sh`) its push is not older than the last automatic deploy and no manual deploy started after it (host order rule, `production-deploy-order-gate.sh`). Every deploy updates **every** component: migrate, api, worker, historical-replay-worker, clob-capture, the capture supervisor and admin/user.
   - **Manual** (`workflow_dispatch`, for rollback and special operations): needs `vars.PRODUCTION_MANUAL_DEPLOY_ENABLED == 'true'`, takes `release_run_id` + `confirm_git_sha`. Every manual run first waits for the `manual-approval` job in the `production-capture` environment (required reviewer, no secrets); the deploy job always runs in `production-deploy`, which alone holds the SSH secrets. There is no `recreate_capture` input.
   - Separate queues: `pom-market-production-deploy-auto` / `-manual`. A running deploy is never cancelled, an automatic run never replaces a waiting manual one, and the host flock serializes cutovers.
   - Both paths check the publish run's provenance (`check-release-run.py`), `verify-deploy-authorization.sh` and ancestry on `main`, then run the SSH cutover. The legacy `PRODUCTION_DEPLOY_ENABLED` must stay unset or false, so re-runs of pre-split runs cannot deploy. Preflight, identity, rollback: [docs/deployment/RELEASE_AND_DEPLOY.md](../../../docs/deployment/RELEASE_AND_DEPLOY.md).

**GDSM DB release gate (mandatory for agents)**

- Do **not** add `paths:` filters to `push` on `main` for `backend-image.yml`.
- When `requires-gdsm-db-validation.sh` is `true` for a `main` push, `publish-registry` must not run unless `gdsm-db-validation` succeeded inside **this** workflow (`needs` + explicit `if` on `required` and job `result`).
- A separate workflow (e.g. feature-branch GDSM) is **not** a substitute gate for backend publish.
- Do **not** add a second backend image build to GDSM workflows — only `postgres:16-alpine` for tests.
- One immutable **`POM_BACKEND_IMAGE_CONFIG_DIGEST`** still applies to migrate / api / worker on a given release.
- Successful GHCR publish does **not** prove production deploy succeeded; deploy is the separate `production-deploy.yml` workflow.
- Do not bypass a failed required GDSM validation by manual image publish or Coolify rebuild from Git.

**Trigger policy**

- **Every push to `main`** must run the backend release pipeline (workflow runs on all `main` pushes — path filters must not skip production-relevant backend/deploy changes).
- PRs may use narrower path filters to save CI cost.
- `workflow_dispatch` remains for `publish_only`, `git_ref` override, and manual publish.
- **Automatic deploy from `main` is a permanent rule.** Every successful push to `main` deploys itself to production; that is the normal release path, not an option.
  - Agents must **not** switch it off: no setting `PRODUCTION_AUTO_DEPLOY_ENABLED` to anything but `true`, no removing the `workflow_run` trigger or its conditions.
  - Agents must not cancel, re-run against an older commit, or otherwise block an automatic deploy run, and must not add an approval to `production-deploy`, without the owner's **explicit** permission for that specific action.
  - A rollback does not need it switched off: a manual deploy holds production until the next push (host order rule).
  - Problems with a release are fixed by a new commit on `main` or a manual rollback dispatch, not by disabling the pipeline.
- **Automatic deploy only of the tip of `main`.** Only `production-deploy.yml` deploys: automatically for the current tip of `main` after its own successful publish (switch `PRODUCTION_AUTO_DEPLOY_ENABLED`), or by a dispatch with the confirmed full SHA. There is no capture pin and no capture switch: capture, its supervisor and the frontends always move with the release; the cutover removes a leftover `POM_CAPTURE_IMAGE`. A partial deploy ends `degraded` (never success); the post-deploy component table (`verify-release-components.py`) checks the running containers and the supervisor process against the release. The host cutover env file cannot set `SKIP_BACKUP`, `SKIP_MIGRATE`, `DEPLOY_MODE` or `DEPLOY_ORDER_AT`.
- Every service in `docker-compose.prod.yml` / `docker-compose.capture.yml` (backend, capture, admin, user) has no `build:` and `pull_policy: never` (enforced by `validate-backend-image-compose.sh`). Image tags are immutable (`push-backend-image.sh` refuses a different image under an existing tag).

**Rebuild policy**

| Artifact | Source | Notes |
|----------|--------|--------|
| Unified backend image | `docker/backend.Dockerfile` | **One image** for migrate, api, worker, historical-replay-worker, `pom-clob-capture` and `pom-capture-supervisor` |
| Capture supervisor | `/usr/local/bin/pom-capture-supervisor` in the release backend image | Every deploy copies it to the unit's host path (sha256 checked against the manifest) and restarts the unit |
| Admin / User UI | `docker/admin.Dockerfile`, `docker/user.Dockerfile` | Built by the `frontend-images` CI job from the release commit, pushed as `pom-market-admin:<sha12>` / `pom-market-user:<sha12>` (GHCR packages must be public), pinned by digest in `POM_ADMIN_*` / `POM_USER_*` |

Backend roles on a given release share **`POM_BACKEND_IMAGE_CONFIG_DIGEST`**.

**Scripts (authoritative)**

- `scripts/deploy/ci-build-backend-image.sh`
- `scripts/deploy/push-backend-image.sh`
- `scripts/deploy/production-remote-cutover.sh`
- `scripts/deploy/ci-ssh-production-deploy.sh`
- `scripts/deploy/production-deploy-entry.sh`
- `scripts/deploy/verify-deployment-handoff.sh`
- `scripts/deploy/flock-probe-free.sh`
- `scripts/deploy/with-production-deploy-lock.sh`
- `scripts/deploy/sync-production-deploy-root.sh`
- `scripts/deploy/compose-backend-recovery.sh`
- `scripts/deploy/post-deploy-verify.sh`
- `scripts/deploy/verify-backend-fleet-digest.sh`
- `scripts/deploy/verify-release-manifest.sh` (`REQUIRE_PUBLISHED=1` on the deploy path)
- `scripts/deploy/verify-deploy-authorization.sh`
- `scripts/deploy/check-production-env.sh` + `production-required-env.list`

---

## 5. One deployment mechanism — Coolify boundaries

Coolify may host Docker, networks, volumes, and routing.

**Coolify must not**

- Independently rebuild **migrate / api / worker** from Git when GHCR already published the qualified image.
- Deploy a different commit than the GitHub Actions release for backend.

**Required Coolify behavior for backend**

- Pre-pulled `POM_BACKEND_IMAGE` + pinned digests in env.
- Compose start equivalent to: `up -d --no-build --pull never` for backend services.
- See [docs/deployment/COOLIFY.md](../../../docs/deployment/COOLIFY.md) § deployment gate.
- Coolify's **stored** application env is what a Coolify Deploy uses for `POM_BACKEND_IMAGE`. The cutover writes the release `POM_*` keys there through the Coolify API after post-deploy verification (`scripts/deploy/coolify-env-sync.sh`; host needs `COOLIFY_APP_UUID`, `COOLIFY_API_URL`, `COOLIFY_API_TOKEN_FILE` in `production-cutover.env`). Preflight refuses a Coolify-managed project when that API is not usable. Never press Coolify Deploy while its stored env names another release.

**`COOLIFY_DEPLOY_WEBHOOK_URL`** (if set in deploy job) must **not** trigger a competing backend rebuild from Git. Use only for approved follow-up (e.g. frontend) aligned with the same release commit.

**Capture** is **outside** `docker-compose.prod.yml`. Supervisor on the host runs compose for `docker-compose.capture.yml` only, with HDD preflight and `--no-build --pull never` on production files.

---

## 6. Database and persistent data

**Never destroy** on routine deploy:

- `postgres-data` volume, user accounts, strategies, orders, executions, wallets, capture Parquet, HDD archive.

**Capture V2 is an independent historical archive (canonical: `AGENTS.md` → “Capture V2 — purpose and architectural philosophy”).**

- Capture V2 is universal research infrastructure for Historical Replay and strategy research — not a component of GDSM or any trading strategy.
- Never tie its recorded market list (`clob_capture_watchlist` / `record_enabled`) to GDSM or any strategy Universe, open orders, positions or worker state; never add dynamic GDSM → Capture V2 watchlist management.
- Never delete historical capture data because a strategy lost interest, closed a position, or removed a market from its Universe; never stop recording for those reasons.
- Capture V2 makes no trading decisions and never places/cancels/executes orders. Historical Replay is strategy-agnostic and must not require a live market connection for recorded history.
- Capture V1 is permanently retired: never restore V1 data, recorder or a V1 compatibility/fallback layer. Full rules and code map: `.cursor/skills/historical-data-recording/SKILL.md`.

**Migrations**

- **Only** linear SQL in `backend/migrations/00NN_*.sql` — never edit applied files.
- **One shot:** `migrate` service / `pom-api --migrate-only` before api/worker.
- API/worker set `POM_SKIP_STARTUP_MIGRATION=true` in prod compose.
- Cutover runs `scripts/deploy/backup.sh` before migrate unless `SKIP_BACKUP=1` (emergency only).

**Forbidden:** `docker volume prune` on production hosts, downgrading schema without approved restore, racing migrations from api and worker.

---

## 7. Automatic recovery after server reboot

Production must **not** depend on a developer laptop.

**After VPS reboot**

| Component | Mechanism |
|-----------|-----------|
| Docker | OS service enabled |
| PostgreSQL | `restart: unless-stopped`, `postgres-data` volume |
| migrate → api → worker | compose depends_on health; `restart: unless-stopped` |
| admin / user | `restart: unless-stopped` |
| Capture container | `restart: "no"` — **supervisor** reconciles desired state |
| Capture supervisor | `deploy/pom-capture-supervisor.service` `Restart=always` |
| HDD mount | fstab + `CAPTURE_HDD_CHECK_SCRIPT` / findmnt; fail-closed |

**PostgreSQL resilience:** API and Worker use `ResilientDbPool` (transient reconnect). Capture uses the same pattern. Supervisor retries DB at startup.

**Capture recovery**

- `supervisor_desired = running` → reconcile starts container when HDD OK.
- Production compose up: `--no-build --pull never`; `POM_BACKEND_IMAGE` from repo `.env`.
- Stale supervisor PID lock reclaimed via `flock` (see historical-data-recording skill).

**Trading safety on recovery**

- Rely on existing idempotency: ingest keys, DB constraints, execution records, `CONFIRM_LIVE_TRADING` gates.
- **Do not** synthesize L2 history for outage intervals (honest gaps — historical-data-recording skill).
- **Do not** flip PAPER ↔ LIVE on restart.
- Recovery continues state from PostgreSQL; it is not a new trading session.

**Reboot test** (required before claiming production recovery is proven)

Record **PASS / FAIL / BLOCKED** with evidence:

- [ ] Docker and compose services up without SSH manual `docker start`
- [ ] Postgres same volume; spot-check data
- [ ] API `/health` ok; Worker processing
- [ ] Capture supervisor healthy; container running; new events after WS reconnect
- [ ] HDD mount + marker; no writes to wrong disk
- [ ] Fleet digest matches release manifest
- [ ] No duplicate order burst / duplicate copy decisions (logs + DB spot check)
- [ ] GDSM paper tick resumes (worker logs)

Until a real controlled reboot test passes, state **BLOCKED** for “verified recovery” — policy still applies as the target.

---

## 8. Post-deploy verification (required)

A green Docker build or Actions job is **not** deployment success.

Minimum checks (automated + spot):

- `scripts/deploy/post-deploy-verify.sh`
- `scripts/deploy/verify-backend-fleet-digest.sh`
- `scripts/deploy/verify-release-components.py` — component table (expected vs actual commit and digest, health) for every running component, the supervisor process included
- API health body `"status":"ok"`
- Migration head matches binary (`verify_migration_ledger` / logs)
- Capture supervisor `/status` — no `digest_mismatch`
- Optional: capture ingest spot check, strategy heartbeat

Inspect `scripts/deploy/` for additional gates when changing deploy logic.

---

## 9. Failure handling

| Failure | Action |
|---------|--------|
| Build / qualify fails | Do not publish or deploy |
| Publish fails | Do not deploy |
| Deploy fails | Mark FAILED; investigate; keep previous image running where possible |
| Verify fails | FAILED/BLOCKED; rollback using prior **qualified** manifest (see BACKEND_IMAGE.md rollback) |
| DB migrate succeeded but app rollback | **Do not** auto-downgrade DB — restore from backup if needed |

---

## 10. Agent roles

| Role | May | Must not |
|------|-----|----------|
| **Local coding agent** | Edit repo, tests, workflows, skills; commit/push when user asks | Production SSH, reboot prod, change secrets in chat |
| **Production ops agent** | Diagnose prod, authorized cutover/reboot tests | Edit app repo; bypass GHA; manual backend build |
| **GitHub Actions** | Build, publish, deploy, verify per workflow | — |

Own the task end-to-end: fix → test → push (when authorized) → monitor CI → verify prod → repeat until blocked on missing credentials.

---

## 11. Local development vs production

- Daily dev: `make dev` / `docker-compose.dev.yml` — **not** production truth.
- Local machines **must not** become a second LIVE trading or production capture instance.
- Turning off a dev laptop must **not** stop production.

---

## 12. Reconciled rules (obsolete vs new)

| Old shorthand | Reconciled policy |
|---------------|-------------------|
| “Do not deploy unless user asks” (AGENTS.md) | **Local agents** do not run production cutover, reboot or webhook without an explicit user request. Pushing to `main`, when the user asked for a push, **is** a production deploy: GitHub Actions deploys every successful `main` push automatically, and that is permanent. Tell the user so before pushing. Never disable or cancel it without the owner's explicit permission. |
| Coolify “git push deploy” | Allowed only if it does **not** rebuild backend independently; backend from GHCR digest. |
| Capture supervisor only on server | Still true — supervisor binary may need separate install on capture host; image digest must match fleet. |

---

## 13. Mandatory frontend validation (local coding agents)

**Permanent rule:** Frontend work is **not** done when code “looks right” or TypeScript errors are gone in the editor. **Lint** (when configured), **production build**, and **relevant tests** must run for every affected package before the task is reported complete.

**Applies when** creating, modifying, or refactoring any of:

- `apps/user` (User Dashboard), `apps/admin` (Admin Console)
- Shared UI packages (`packages/historical-data-ui`, `packages/api-client`, `packages/format`, etc.) when consumed by those apps
- Next.js pages, layouts, components, hooks, frontend utilities, TS types, frontend config, CSS

**Does not apply** to backend-only tasks unless frontend files are also changed.

Run commands from the **repository root** with `pnpm` (see root `packageManager` / `pnpm-workspace.yaml`). If `pnpm` is unavailable locally, use the equivalent **`docker build -f docker/<app>.Dockerfile .`** step that runs `pnpm --filter … build` inside the image (same as CI/Coolify) and report what was executed — never claim PASS without running a command.

### A. Lint (mandatory attempt)

For **each affected frontend package**, read `package.json` `scripts.lint` and run it, e.g.:

```bash
pnpm --filter @pom/user lint
pnpm --filter @pom/admin lint
pnpm --filter @pom/historical-data-ui lint   # when that package is touched
```

- If a `lint` script **exists** and fails: fix issues introduced by your change, rerun lint, do not mark complete while failing.
- If a `lint` script is **missing**: report **Frontend lint: BLOCKED** with the exact package path (`no "lint" script in package.json`). Do not silently skip and do not claim PASS.
- Do not substitute unrelated tools unless the package documents them in `scripts`.

### B. Production build (mandatory)

Run a **production** build for every affected app:

```bash
pnpm --filter @pom/user build
pnpm --filter @pom/admin build
```

Root shortcuts (equivalent): `pnpm build:user`, `pnpm build:admin`.

- `next build` includes type-checking; a green build is required for completion.
- If the local build fails due to **infrastructure** (e.g. permission on `apps/*/.next`, `pnpm` not installed) but **Docker** `docker build -f docker/user.Dockerfile .` or `docker/admin.Dockerfile` succeeds with typecheck, report build **PASS** with both commands noted; if Docker also fails on types, **FAIL**.
- Fixing build failures from your diff is required before completion.

### C. Relevant tests (mandatory when behavior changed)

Run targeted tests for touched code, e.g.:

```bash
pnpm --filter @pom/user test
pnpm test:historical-data-ui
# or from apps/user:
npx vitest run path/to/changed.test.ts
```

Add or update tests when behavior changes. Report **FAIL** if new regressions appear; report **BLOCKED** only with an exact reason (missing runner, DB, etc.).

### D. Failure handling

1. Investigate failures caused by the change (not unrelated pre-existing suite noise — note those separately).
2. Fix and **rerun** all required checks (lint attempt, build, tests).
3. Do not report the task complete while mandatory checks are **FAIL** for reasons your change introduced.

### E. Required completion table (every frontend task)

Include in the final report:

| Check | Result |
|-------|--------|
| Frontend lint | PASS / FAIL / BLOCKED |
| Frontend production build | PASS / FAIL / BLOCKED |
| Relevant tests | PASS / FAIL / BLOCKED |

List **exact commands** executed. Never mark PASS for a check that was not run.

**Backend-only tasks:** omit this table unless frontend files were modified.

---

## Change log

| Date | Change |
|------|--------|
| 2026-12-14 | Added mandatory Capture V2 architecture/independence block and canonical reference | Capture V2 is an independent universal historical archive, not a GDSM component; see `AGENTS.md` canonical block and historical-data-recording skill |
| 2026-12-14 | Resilient deploy transport: SSH key only in an ephemeral agent, keepalives, a remote result wrapper with reconnect/poll, staging kept on failure, registry probe and bounded image pulls. The cutover runs a patched copy of the Coolify compose (no `build:`, `${POM_ADMIN_IMAGE}`/`${POM_USER_IMAGE}`, `pull_policy: never`); the stored raw is updated after verification through the application model (the API does not accept raw) or the owner UI, and auto-deploy stays off. The extra market hostname is added to the user domains. Supervisor management bind restricted to loopback plus the API network gateway. |
| 2026-12-13 | Unified release: every deploy updates every component (backend, capture, supervisor from the image, admin/user from CI images). Capture pin and `recreate_capture` removed; manifest v2; component table; `degraded` status; automatic monotonic order (no older release over a newer one). |
| 2026-12-13 | Automatic deploy from `main` is a permanent rule; agents never disable or cancel it without explicit owner permission. Separate auto/manual queues; host deploy order rule (a manual deploy holds until the next push); release-run provenance check (workflow id 440216163). |
| 2026-12-13 | Automatic deploy after a successful `main` publish (`workflow_run`, `PRODUCTION_AUTO_DEPLOY_ENABLED`, tip-of-main only); `production-capture` environment for capture releases; capture pin `POM_CAPTURE_IMAGE` (both superseded by the unified release). |
| 2026-12-13 | Coolify stored env kept on the running release (`coolify-env-sync.sh`); Coolify-managed project without API refused in preflight. |
| 2026-12-12 | Deploy split into manual `production-deploy.yml`; preflight before mutation; immutable tags; no backend `build:` in prod compose. |
| 2026-12-05 | §13 mandatory frontend lint/build/tests for local coding agents. |
| 2026-12-04 | Initial canonical operating policy (Git, CI/CD, recovery, agent roles). |