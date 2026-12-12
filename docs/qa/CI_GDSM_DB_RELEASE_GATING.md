# CI: GDSM DB tests, PostgreSQL readiness, and backend release gating

## Summary

GDSM selection lifecycle DB tests exercise real PostgreSQL migrations and persistence. Backend GHCR publication on `main` (and registry `workflow_dispatch`) must not proceed when required GDSM tests have not **passed** inside **Backend image**, against the **same immutable source SHA** as the built/published image.

## Immutable release source SHA

Job `resolve-release-source` (`scripts/ci/resolve-release-source-sha.sh`) is the authority:

| Event | Source SHA |
|-------|------------|
| `push` to `main` | `github.sha` |
| `pull_request` | `github.sha` (PR head; used for detect only — no publish) |
| `workflow_dispatch`, empty `git_ref` | `github.sha` |
| `workflow_dispatch`, non-empty `git_ref` | `git rev-parse git_ref^{commit}` (fetch if needed; **fail closed** if unresolvable) |

`qualified-build` must produce `POM_GIT_SHA_FULL` equal to that SHA. `detect-gdsm-db-validation` and `gdsm-db-validation` check out / evaluate **that SHA**. `gdsm-selection-db-reusable.yml` receives `inputs.source_sha`.

**Deploy identity:** migrate / api / worker share one `POM_BACKEND_IMAGE_CONFIG_DIGEST` from the published manifest — never a separate ad-hoc build.

## Root cause (2026-12-05 incident)

Postgres init race before `cargo test`; parallel publish without in-workflow GDSM gate. See git history for the original incident run IDs.

## Readiness contract

`scripts/lib/postgres-test-readiness.sh` (via `ensure-test-databases.sh`):

| Rule | Behavior |
|------|----------|
| Start once | `docker compose up -d --wait postgres` when supported, then stable probes |
| Health (compose has healthcheck) | **Require explicit `healthy`** — treat `""`, `starting`, `unhealthy`, `restarting` as not ready |
| Stable probes | Default 2 consecutive `pg_isready` successes while health is acceptable |
| Timeout | `POSTGRES_READINESS_TIMEOUT_SEC` (120) → **explicit nonzero** + `compose ps` / logs |
| SQL | Transient connection errors retried; permission/syntax fails immediately |

## Which workflow runs GDSM DB tests

| Trigger | GDSM suite |
|---------|------------|
| PR / feature `push` (non-`main`) | `gdsm-selection-db.yml` → reusable workflow at `github.sha` **once** |
| `main` push | `backend-image.yml` → `gdsm-db-validation` when detector `required=true` **only** (not duplicate standalone workflow) |
| `backend-image` PR | Builds only — **no** in-workflow GDSM job (avoids duplicate with `gdsm-selection-db.yml`) |
| `workflow_dispatch` + `publish_registry` | Same gate as `main` when publishing |

**Backend image `push` on `main` remains unconditional** (no path filters).

## Workflow graph

```mermaid
flowchart TD
  resolve[resolve-release-source]
  detect[detect-gdsm-db-validation]
  build[qualified-build]
  gdsm[gdsm-db-validation]
  pub[publish-registry]
  deploy["production-deploy.yml (manual dispatch)"]
  resolve --> detect
  resolve --> build
  detect --> gdsm
  build --> gdsm
  detect --> pub
  build --> pub
  gdsm --> pub
  pub --> deploy
```

### Path detector

`scripts/ci/requires-gdsm-db-validation.sh` + `scripts/ci/gdsm-db-validation-paths.txt` on **`GDSM_VALIDATION_SOURCE_SHA`**.

- `push`: `before..source`
- `pull_request`: `base..source`
- `workflow_dispatch`: `merge-base origin/main source..source` (fallback: parent or `git show` — fail closed)

### Publish gate (`publish-registry` `if:`)

Semantic mirror: `scripts/ci/evaluate-backend-publish-gate.py`.

- Detector **failure** or **skipped** (e.g. unresolved `git_ref`) → publish **blocked**
- `required=true` and GDSM **not success** (failure or skipped) → publish **blocked**
- PR → publish **blocked** (no GHCR publish on PR)
- `publish_only` → existing policy; detector forces `required=false`

## Local verification

```bash
bash scripts/test-postgres-test-readiness.sh
bash scripts/ci/test-resolve-release-source.sh
bash scripts/deploy/test-ci-gdsm-release-gating.sh
bash scripts/test-gdsm-selection-db.sh
bash scripts/test-gdsm-selection-db-integration.sh   # needs Docker
bash scripts/deploy/test-production-deploy-reliability.sh
# If backend/target is not writable:
CARGO_TARGET_DIR=/tmp/pom-gdsm-ci-target bash scripts/test-gdsm-selection-db.sh
```

## Troubleshooting

| Observation | Likely cause |
|-------------|----------------|
| `shutting down` before Cargo | Readiness / infra — not assertion failure |
| Cargo / migration error | Code or schema regression |
| Publish skipped, `required=true` | Inspect **Backend image** → `gdsm-db-validation`, not only standalone GDSM check |
| Dispatch with `git_ref` | Confirm `resolve-release-source` and build metadata SHA match |

## CI failure vs publish vs deploy

| Stage | Meaning |
|-------|---------|
| Red GDSM in Backend image | Do not treat release as GDSM-validated |
| Green publish | Image at `ghcr.io/yuriyzagorulko/pom-market-backend:<short-sha>` + config digest in manifest |
| Deploy | Separate manual workflow `production-deploy.yml` (release run id + confirmed SHA); a publish never deploys — see [RELEASE_AND_DEPLOY.md](../deployment/RELEASE_AND_DEPLOY.md) |