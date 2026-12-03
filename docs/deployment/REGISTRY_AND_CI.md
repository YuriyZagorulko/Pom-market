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
| `push` / `pull_request` (backend paths) | Build + verify + upload artifact. **No registry push.** |
| `workflow_dispatch` + `publish_registry: false` | Build at `git_ref` input + artifact |
| `workflow_dispatch` + `publish_registry: true` | Requires **`registry-publish` environment approval** → `push-backend-image.sh` |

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

1. Merge approved code to `main`.  
2. CI builds on path changes (no publish).  
3. Operator runs **workflow_dispatch** for release SHA with `publish_registry: true` after `registry-publish` approval.  
4. Download artifact → Coolify env (`docs/deployment/coolify-pom-backend.env.example`).  
5. Pre-pull on VPS + capture by `POM_REGISTRY_MANIFEST_DIGEST`.  
6. Coolify **Custom Start:** `up -d --no-build --pull missing` (see [PRODUCTION_AGENT_RUNBOOK.md](PRODUCTION_AGENT_RUNBOOK.md)).  
7. `verify-backend-fleet-digest.sh` — **config** digest.  
8. Capture cutover (S11) — **separate approval**.

Production **never** auto-deploys from CI push alone.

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

- [BACKEND_IMAGE.md](BACKEND_IMAGE.md) — digest semantics  
- [PRODUCTION_AGENT_RUNBOOK.md](PRODUCTION_AGENT_RUNBOOK.md) — deploy phases  
- [registry.defaults.env.example](../../scripts/deploy/registry.defaults.env.example)  