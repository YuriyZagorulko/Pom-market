# Registry, CI/CD and release identity

## Registry (GHCR)

| Item | Value |
|------|--------|
| GitHub repo | `YuriyZagorulko/Pom-market` |
| Backend image repository | **`ghcr.io/yuriyzagorulko/pom-market-backend`** |
| Immutable tag | Git short SHA (12 chars), e.g. `a9e4d8afc9c6` |
| Platform | `linux/amd64` |
| **Not used for prod** | `:latest`, `:prod`, floating local tags |

Secrets (GitHub / operator — **never in git**):

| Secret | Purpose |
|--------|---------|
| `GITHUB_TOKEN` | Publish job `packages:write` (default) |
| Optional `REGISTRY_TOKEN` | Fine-grained PAT if package permissions differ |
| Coolify registry login | Read-only GHCR token on VPS + capture host |

Create GitHub Environment **`registry-publish`** with required reviewers so push never runs on ordinary `git push` to `main`.

---

## Images in scope

| Image | Dockerfile | Services | CI in this workflow |
|-------|------------|----------|----------------------|
| **Unified backend** | `docker/backend.Dockerfile` | migrate, api, worker, clob-capture | **Yes** — `backend-image.yml` |
| Admin | `docker/admin.Dockerfile` | admin | Separate (Coolify build or future workflow) |
| User | `docker/user.Dockerfile` | user | Separate |

One backend image, three binaries — architecture already unified.

---

## Release identity (resolve blocker `a9e4d8a`)

| Layer | What identifies the release |
|-------|-----------------------------|
| **Git** | `a9e4d8afc9c6d4dc4d8ad7801afe5c56fe98cbf6` |
| **Binary content** | SHA256 in `backend-manifest.json` (canonical) |
| **Fleet / supervisor** | **Image config digest** (`docker inspect .Id`) |
| **Registry pull** | **Platform manifest digest** (after push) |

### Why config digest changes between builds

Image **config digest** includes OCI config JSON (labels, env, history).  
`org.opencontainers.image.created` / `BUILD_TIME` differ when:

- `build-backend-image.sh` uses wall-clock time (default local), or
- `POM_USE_GIT_COMMIT_TIME=1` (CI) uses **git committer timestamp**.

**Same Git commit + same `POM_USE_GIT_COMMIT_TIME=1` + same builder** → stable config digest for that pipeline.  
**Different build times** → different config digest **even when binary SHA256 match**.

**Do not treat** `sha256:83a75d03…` and another short id (e.g. `becd829…`) as interchangeable without `verify-backend-image.sh` + binary SHA256 check.

**Approved local reference (release `a9e4d8a`, wall-clock build):**

- Config digest: `sha256:83a75d03d9124a61b68ba94f200173d4b25dfcb532b90dda3641f5b0a6493b98`
- Binaries: pom-api / worker / clob-capture SHA256 per release record (verified on tag `pom-market-backend:a9e4d8afc9c6`)

**Canonical production artifact after CI publish:** `release-manifest.json` from CI artifact (config + manifest digests from that run).

---

## CI workflow

File: **`.github/workflows/backend-image.yml`**

| Trigger | Behavior |
|---------|----------|
| `push` to `main` (backend paths) | **Qualified build** → verify manifest → artifact → **Publish to GHCR** → **Deploy production** (if `production-deploy` secrets configured) |
| `pull_request` (backend paths) | Qualified build + artifact only. **No publish / deploy.** |
| `workflow_dispatch` + `publish_registry: false` | Qualified build at optional `git_ref` + artifact |
| `workflow_dispatch` + `publish_registry: true` | Publish (and deploy when not `publish_only`) after qualified build or `prior_run_id` artifact |

### Frontend validation

File: **`.github/workflows/frontend-build.yml`** (validation only — never publishes or deploys)

| Step | Command |
|------|---------|
| Install | `pnpm install --frozen-lockfile` (pnpm 9.15.9 via `pnpm/action-setup`, Node 20) |
| User dashboard build | `pnpm --filter @pom/user build` (`next build`) |
| Admin console build | `pnpm --filter @pom/admin build` (`next build`) |
| User dashboard tests | `pnpm --filter @pom/user test` (Vitest) |
| TypeScript | `pnpm --filter @pom/user exec tsc --noEmit` |

Triggers: `pull_request` for `apps/**`, `packages/**`, root package/lockfile, and this workflow; every `push` to `main`; `workflow_dispatch`. It is a validation gate only — the backend release pipeline above stays the sole publisher/deployer.

Locally the same build can be run without touching a root-owned `.next` (Docker build artifact):

```bash
cd apps/user && NEXT_DIST_DIR=.next-user-build ./node_modules/.bin/next build
cd apps/admin && NEXT_DIST_DIR=.next-admin-build ./node_modules/.bin/next build
```

**Checkout architecture (workflow_dispatch):**

1. **CI tooling** — commit that contains this workflow (scripts, validators).  
2. **`build-src/`** — `git_ref` input (e.g. `a9e4d8a`) — **only** Docker build context; does not need newer CI scripts inside that commit.  
3. **Publish job** — loads `pom-market-backend-image.tar` from build artifact; **no rebuild**.

Steps (build job):

1. Dual checkout as above (single checkout on `push` / `pull_request`)  
2. `ci-build-backend-image.sh` (`POM_BUILD_CONTEXT`, `POM_USE_GIT_COMMIT_TIME=1`, `linux/amd64`)  
3. `validate-backend-image-compose.sh`  
4. Upload `.deploy/backend-image.env` + `release-manifest.json`

Scripts:

```bash
scripts/deploy/ci-build-backend-image.sh    # build + binary verify + manifest JSON
scripts/deploy/push-backend-image.sh        # push tag only; verify pulled config digest
scripts/deploy/generate-release-manifest.sh
scripts/deploy/verify-backend-binaries.sh
```

---

## Operating model

1. Merge approved code to `main` (app + CI paths).  
2. **Qualified build** workflow runs on push (`Backend image` → job **Qualified build**).  
3. **Publish to GHCR** runs on the same push (environment `registry-publish` if protected).  
4. **Deploy production** is a separate workflow, `.github/workflows/production-deploy.yml`.
   - **Automatic path** (permanent; `PRODUCTION_AUTO_DEPLOY_ENABLED=true`). It starts after a successful **Backend image** push run on `main` (workflow id 440216163) and deploys that release when its commit is still the tip of `main` and no manual deploy started after the push. It updates every component (backend services, capture, capture supervisor, admin, user).
   - **Manual path.** For rollback and special operations, an operator dispatches it from `main` with the publishing run id and the confirmed full commit SHA. This needs `PRODUCTION_MANUAL_DEPLOY_ENABLED=true`. Every manual run first waits for the `manual-approval` job in the `production-capture` environment (required reviewer, no secrets); the deploy itself runs in `production-deploy`.
   - Keep the old `PRODUCTION_DEPLOY_ENABLED` unset or false, so re-runs of pre-split runs cannot deploy.
   - SSH secrets live only in the `production-deploy` environment (see below). `production-capture` holds the approval, not secrets.

   Rules, preflight and rollback: [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md).  
5. Manual fallback: download `pom-backend-release-published-*` artifact → unique `/tmp/pom-backend-release-<run_id>/` staging → `with-production-deploy-lock.sh` exec `production-deploy-entry.sh` on VPS (see [DEPLOYMENT_RELIABILITY.md](DEPLOYMENT_RELIABILITY.md)).

**Deploy secrets (Environment `production-deploy` only):**

| Secret | Purpose |
|--------|---------|
| `PRODUCTION_SSH_HOST` | VPS IP or hostname |
| `PRODUCTION_SSH_USER` | SSH user |
| `PRODUCTION_SSH_PRIVATE_KEY` | OpenSSH private key (`github_actions`), real newlines |
| `PRODUCTION_SSH_PORT` | WAN SSH port (**22602** on this host; script default 22602, never 22) |
| `PRODUCTION_DEPLOY_ROOT` | Path to git checkout with compose files |
| `COOLIFY_DEPLOY_WEBHOOK_URL` | Optional; **not** auto-invoked by `ci-ssh-production-deploy.sh` (avoids competing deploys) |

Empty Environment secrets override same-named repository secrets. Set these on Environment **`production-deploy`**, not as blank environment placeholders.

Post-deploy gate: `scripts/deploy/post-deploy-verify.sh` (fleet digest + API `/health` + optional capture supervisor).

**Deployment reliability** (serialization, compose recovery, SHA pinning, extended verify): [DEPLOYMENT_RELIABILITY.md](DEPLOYMENT_RELIABILITY.md).

---

## Coolify variables (who needs what)

| Variable | migrate/api/worker compose | Capture compose `.env` | Supervisor only |
|----------|---------------------------|------------------------|-----------------|
| `POM_BACKEND_IMAGE` | **Required** | **Required** | No |
| `POM_BACKEND_IMAGE_CONFIG_DIGEST` | Recommended (docs) | Optional | Via `POM_BACKEND_IMAGE_DIGEST` |
| `POM_BACKEND_IMAGE_DIGEST` | Alias | Optional | **Yes** (config digest) |
| `POM_REGISTRY_MANIFEST_DIGEST` | For pre-pull scripts | For pre-pull | No |
| `POM_GIT_SHA` / `POM_GIT_SHA_FULL` | Only if rebuilding | Only if rebuilding | No |
| `POM_BUILD_TIME` / `POM_REQUIRE_GIT_SHA` | Only if rebuilding | Only if rebuilding | No |
| `POM_PULL_PLATFORM` | Optional | Optional | No |

Alias: `POM_BACKEND_REGISTRY_MANIFEST_DIGEST` in runbooks = **`POM_REGISTRY_MANIFEST_DIGEST`** (same field).

---

## Related

- [.cursor/skills/pom-market/SKILL.md](../../.cursor/skills/pom-market/SKILL.md) — canonical agent operating policy (Git, CI/CD, recovery)  
- [BACKEND_IMAGE.md](BACKEND_IMAGE.md) — digest semantics  
- [PRODUCTION_AGENT_RUNBOOK.md](PRODUCTION_AGENT_RUNBOOK.md) — deploy phases  
- [registry.defaults.env.example](../../scripts/deploy/registry.defaults.env.example)  