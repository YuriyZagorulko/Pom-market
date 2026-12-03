# POM Market — Pre-Production Deployment Audit

**Audit date:** 2026-12-01  
**Scope:** Local repository only. No production access, no deploy, no schema changes on external databases, no code or config fixes applied for this audit.  
**Repository path:** `/home/yuri/Desktop/my/projects/Pom-market`

---

## 1. Git state and code version

| Item | Value |
|------|--------|
| Branch | `main` |
| HEAD | `491cf582fdead10ce351c7a483b101f25c77f68d` |
| Remote tracking | `ahead of origin/main` by **2** commits (`origin/main` reachable) |
| Last commits | `491cf58 WIP`, `257c0ee WIP` |

**Working tree (not cleaned, not switched):**

- **41** tracked files modified (≈3269 insertions, 426 deletions)
- **30+** untracked paths (migrations `0057`–`0063`, `historical_replay/`, `strategy_lab/`, API modules, UI routes, integration tests, docs)
- **~71** paths affected in `git status` overall

**Critical:** At **committed HEAD**, the tree ends at migration **`0056_watchlist_icon_url.sql`**. There is **no** `historical_replay`, `strategy_lab`, migrations `0057`–`0063`, or user UI under `apps/user/src/app/strategy-lab/` / `historical-replay/` in HEAD. The release features exist only in the **uncommitted working tree**. A production deploy from `main` @ HEAD would **not** include this release.

Committed migrations at HEAD: `0001` … `0056` (linear).  
Embedded migration head in **current workspace build:** **63** (`verify-embedded-migrations.sh`).

---

## 2. Actual release scope (code truth)

Assessment is against **working tree** (intended release), with HEAD noted where different.

### In scope (implemented in working tree)

| Area | Status | Evidence |
|------|--------|----------|
| **Historical Replay — core** | Implemented | `0059`–`0061`, `backend/src/historical_replay/*`, `historical_replay_http.rs`, worker `tick_replay_runs` |
| **Decision Audit Trail** | Implemented | `0060_gdsm_replay_decisions.sql`, `append_decisions`, API `/decisions`, `/decisions/export` |
| **Analytics Report** | Implemented | `0061`, `build_analytics_report`, API `/analytics`, `/analytics/timeline` |
| **`max_daily_loss_usd` policy** | Implemented | `historical_replay/config.rs` + use in `worker.rs` and HTTP spec builders |
| **Strategy Lab P1** | Implemented | `0062_gdsm_strategy_lab.sql`, CRUD + lock, `strategy_lab_http.rs`, UI `/strategy-lab`, `/strategy-lab/new` |
| **Strategy Lab P2** | Implemented | `tick_strategy_lab_experiments`, start/cancel/progress API, `0063` (`cancel_requested`), detail UI with polling |
| **Capture / retention (adjacent)** | In same diff | `0057`–`0058`, supervisor reconcile, watchlist retention, historical-data UI tweaks |
| **User UI navigation** | Implemented | `desk.tsx` links Hist. Replay + Strategy Lab |

### Not in scope / not implemented

| Area | Status |
|------|--------|
| **Strategy Lab P3** (comparison metrics API) | Not implemented (`experiment_report` column only; no comparison endpoints) |
| **P4** charts / experiment report UI | Not implemented |
| **P5** grid search | Not implemented |
| **P6** time slices / robustness | Not implemented |

### HEAD vs working tree

Production or Coolify building **git `main` @ HEAD** ships capture supervisor and migrations through **56** only — **not** Historical Replay or Strategy Lab.

---

## 3. Database and migrations

### Migration chain (repo working tree)

- **Engine:** SQLx embedded chain in `backend/migrations/` (not Alembic).
- **Head (workspace):** **63** — file `0063_strategy_lab_batch_status.sql`.
- **Linearity:** `embedded_migrations_are_sequential_and_include_head` passes; `verify-embedded-migrations.sh` reports 63 files, single chain.
- **Scripts:** `verify-migration-checksums.sh` — all on-disk files consistent with embedded checksums (against local DB used by script; empty/unmigrated DB reported “not applied” for all versions — expected).

### New migrations relative to documented production baseline

Documentation (`docs/deployment/MIGRATIONS.md`, `PRODUCTION_READINESS.md`) still states production head **51** (`0051_historical_data_catalog.sql`).  
**Committed** repo already includes **52–56** (not in those docs).  
**Working tree** adds **57–63**:

| Ver | File | Summary | Lock / risk notes |
|-----|------|---------|-------------------|
| 57 | `historical_watchlist_retention.sql` | Watchlist retention columns + `clob_capture_retention_runs` + RLS | `ADD COLUMN IF NOT EXISTS`; new table; admin RLS |
| 58 | `capture_supervisor_reconcile.sql` | `SECURITY DEFINER` `capture_supervisor_note_reconcile` | Function replace; worker-only guard |
| 59 | `gdsm_historical_replay.sql` | `gdsm_replay_runs`, `gdsm_replay_journal`, RLS | New tables; indexes on status |
| 60 | `gdsm_replay_decisions.sql` | Decisions table + `audit_summary` on runs | FK `ON DELETE CASCADE` from run |
| 61 | `gdsm_replay_analytics.sql` | `analytics_report` column + partial index | `ALTER ... IF NOT EXISTS` |
| 62 | `gdsm_strategy_lab.sql` | Experiments + variants, RLS, soft delete, FKs | See below |
| 63 | `strategy_lab_batch_status.sql` | Adds `cancel_requested` to experiment status check | Constraint drop/recreate (brief metadata lock) |

### `0062_gdsm_strategy_lab.sql` (focused review)

- Tables: `gdsm_strategy_experiments`, `gdsm_strategy_experiment_variants`.
- **RLS:** `FORCE ROW LEVEL SECURITY`; policies use `app_user_id()` / `app_is_worker()`; variants scoped via experiment ownership.
- **Soft delete:** `deleted_at` on experiments; list indexes `WHERE deleted_at IS NULL`.
- **FKs:** `user_id` → `users` `ON DELETE CASCADE`; `replay_run_id` → `gdsm_replay_runs` **`ON DELETE SET NULL`**; `baseline_variant_id` → self **`ON DELETE SET NULL`**; `experiment_id` on variants **`ON DELETE RESTRICT`**.
- **Re-run safety:** `CREATE TABLE IF NOT EXISTS`, `CREATE INDEX IF NOT EXISTS`, idempotent policy drops.
- **Irreversibility:** Dropping new tables would lose experiment metadata; replay runs remain if created (by design).

### Production migration head (unknown)

**Not verified on production.** Required from production agent (read-only):

```sql
SELECT version, description, installed_on
FROM _sqlx_migrations
ORDER BY version DESC
LIMIT 15;
```

Also: API/worker log line `migration_head = …` and `migration ledger verified`.

### Local DB

- `pommarket_test` on **127.0.0.1:5440** — **not running** (`pg_isready` failed). No integration tests executed against DB.
- **Do not** assume local DB equals production.

### Transition plan (conceptual)

1. Confirm current production `version` (likely **≤51** per docs, possibly **56** if a partial deploy occurred).
2. Run one-shot `migrate` (`pom-api --migrate-only`) through **63** before or with new api/worker images (compose already enforces `migrate` → success → api/worker).
3. **Never** edit applied migration files; rebuild images from the same revision as migrations.

---

## 4. Backend and API audit

| Check | Result |
|-------|--------|
| `cargo build --release` | **Passed** (warnings only: unused code/dead_code, no errors) |
| Strategy Lab routes | Registered in `api/mod.rs`; base `/api/v1/strategy-lab/...` |
| Historical Replay routes | Registered; full lifecycle + decisions + analytics |
| Authentication | All Strategy Lab handlers use `require_user(..., Some("user"))` |
| User ownership | Store/orchestrator queries bind `user_id` |
| RLS bypass | Worker uses `begin_as(..., "worker")`; no app-user path skips RLS for lab tables |
| Debug / localhost in API paths | No matches in `backend/src/api` for localhost dev URLs |
| `max_daily_loss_usd` | Documented policy implemented in `apply_replay_gdsm_defaults` |

**Compatibility:** New routes are additive. Old frontends ignore unknown paths. Historical Replay uses separate tables from live GDSM (`gdsm_strategies`). Strategy Lab only queues `gdsm_replay_runs` via existing launch path — does not alter live GDSM worker loop.

**Stale snapshots:** Lock flow materializes `config_snapshot` + `config_hash`; start rejects missing snapshots. Replay worker validates config JSON when claiming runs.

**Risk:** If **API/worker are upgraded** but **migrate not applied**, `verify_migration_ledger` / missing tables will block startup (fail-safe). If **migrate applied** but **worker old**, Strategy Lab experiments stay `queued` forever (orchestration tick missing).

---

## 5. Worker and orchestration

| Topic | Finding |
|-------|---------|
| Strategy Lab discovery | `worker.rs` spawns loop: `tick_replay_runs` then `tick_strategy_lab_experiments` every 2s |
| Replay claim atomicity | `claim_run` uses `FOR UPDATE SKIP LOCKED` on `gdsm_replay_runs` |
| Sequential variants | `any_active_replay_globally` blocks second replay; one variant at a time |
| Experiment selection | One active experiment (`running` / `cancel_requested`) or first `queued` |
| Restart | Variants with existing `replay_run_id` resume `running` without re-queue |
| Cancel | `cancel_requested` skips pending variants; syncs with replay `stopped` |
| Soft delete | Sets `deleted_at`; worker lists `deleted_at IS NULL` only |
| Failed replay | Variant → `failed`; experiment may end `failed` |
| Old worker jobs | Copy/trading loops unchanged; new replay uses `gdsm_replay_runs` only |

**Race (medium, multi-worker):** Strategy Lab `start_next_variant` can call `queue_replay_from_config` before conditional `UPDATE`; with **multiple worker processes**, orphan `gdsm_replay_runs` in `ready` are theoretically possible. **Production compose runs a single worker** — acceptable if that invariant holds.

**Safe deploy order (API + worker + DB):**

1. **Postgres** healthy.  
2. **migrate** to head **63** (exit 0).  
3. **Deploy api + worker together** (same image/git revision) — worker must include orchestration tick.  
4. **Frontends** after API (proxy unchanged).  
5. **Stop** if migrate fails, API health fails, or ledger checksum mismatch.

Never leave **new API + old worker** running during Strategy Lab rollout.

---

## 6. Docker / deployment configuration

| Artifact | Role |
|----------|------|
| `docker-compose.prod.yml` | Coolify single file: Postgres, migrate, api, worker, admin, user; **api** read-only CLOB HDD bind + `CLOB_CAPTURE_*` mount guard (see `docs/deployment/CLOB_COOLIFY_STORAGE.md`); `POM_SKIP_STARTUP_MIGRATION=true` on api/worker |
| `docker/backend.Dockerfile` | Copies `backend/migrations` + `src`; release build — **no stale host `target`** |
| `docker/user.Dockerfile` / `admin.Dockerfile` | `pnpm build` inside image; `API_INTERNAL_URL=http://api:4321` |
| CLOB capture / supervisor | **Not** in prod trading stack; RW HDD via `docker-compose.capture.yml` + operator scripts (separate deploy) |

**Images to rebuild for this release:** `migrate`, `api`, `worker` (same backend image), `user`, `admin` (UI + nav + replay/lab pages).

**Stale artifact risks:**

- Host `apps/user/.next` owned by **root** — local `next build` fails with EACCES; **Docker build unaffected** (clean context).
- Untracked `apps/user/.next-host/` — not copied by Dockerfile; ignore for prod.

**Healthchecks:** Postgres `pg_isready`; api `curl /health`; worker curls api; user `/health`; admin `/`.

**Redis/Garnet:** Not used in `docker-compose.prod.yml` for this stack.

---

## 7. Environment variables (production)

Secrets **not** listed. See `docs/deployment/ENVIRONMENT.md` and `.env.production.example`.

### Required for core prod stack

| Variable | Required | Used by | Purpose |
|----------|----------|---------|---------|
| `ENVIRONMENT` | Yes | API, Worker | Production validation |
| `POSTGRES_PASSWORD` | Yes | Postgres | DB superuser |
| `MIGRATION_DATABASE_URL` | Yes | migrate, API, Worker | Migrations + ledger verify |
| `APP_DATABASE_URL` | Yes | API | App role connection |
| `WORKER_DATABASE_URL` | Yes | Worker | Worker role connection |
| `APP_DB_PASSWORD` | Yes | API, Worker | Role bootstrap |
| `WORKER_DB_PASSWORD` | Yes | API, Worker | Role bootstrap |
| `JWT_SECRET` | Yes (secret) | API | Sessions |
| `ENCRYPTION_MASTER_KEY` | Yes (secret) | API, Worker | Vault |
| `USER_ORIGIN` | Yes | API | CORS / cookies |
| `ADMIN_ORIGIN` | Yes | API | CORS |
| `APP_BASE_URL` | Yes | API | Email links |
| `PUBLIC_API_ORIGIN` | Yes in prod | API | CORS |
| `API_INTERNAL_URL` | Yes | Admin, User (build) | `http://api:4321` |
| `BREVO_*` / bootstrap admin | Yes | API | Email + first admin |
| `CONFIRM_LIVE_TRADING` | Yes | API, Worker | Must stay `false` per compose |
| `POM_SKIP_STARTUP_MIGRATION` | Set in compose | API, Worker | `true` after migrate job |

### Optional / safe defaults

| Variable | Used by | Notes |
|----------|---------|-------|
| `LOG_FORMAT`, `RUST_LOG` | API, Worker | `json` recommended |
| `WORKER_POLL_SECONDS`, `POLYGON_LOGS_ENABLED` | Worker | Tunables |
| Polymarket host overrides | API, Worker | Defaults to public hosts |

### Historical Replay / Strategy Lab / CLOB storage (runtime)

| Variable | Required | Used by | Purpose |
|----------|----------|---------|---------|
| `CLOB_CAPTURE_DATA_DIR` | Set in `docker-compose.prod.yml` for **api** (`/data/market_capture`) | API, capture (RW compose), historical replay worker jobs | Parquet catalog root |
| `CLOB_CAPTURE_MOUNT_GUARD` | `1` in prod compose (**api**) and capture compose | API, capture binary | Fail-closed HDD guard |
| `CLOB_CAPTURE_CATALOG_READ_ONLY` | `1` in prod compose (**api**) | API | Read-only catalog; no write probe |
| `CLOB_CAPTURE_DISK_UUID` / `CLOB_CAPTURE_HOST_DATA` | Defaults in prod compose; optional Coolify overrides | **api** bind source on host | Production Seagate paths (`.env.production.example` comments) |
| `HISTORICAL_WATCHLIST_RETENTION_ENABLED` | Off by default (unset) | Worker only if explicitly enabled | Parquet retention deletes — **worker has no HDD mount** in prod compose; enabling without RW path logs warn-and-skip |

**Worker:** no capture HDD bind in `docker-compose.prod.yml`. **Capture / supervisor:** RW mount only via separate capture compose.

No **new mandatory** env vars solely for Strategy Lab schema; replay/lab need a resolvable **capture data path** for tape reads (API via prod RO mount; replay worker via env when jobs run).

### Stale / doc drift

- `docs/deployment/MIGRATIONS.md` head **51** — update after release (audit did not edit docs except this file).

---

## 8. Frontend audit

| Check | Result |
|-------|--------|
| `npx tsc --noEmit` (user) | **Passed** |
| `npx tsc --noEmit` (admin) | **Failed** — `packages/historical-data-ui/src/recording-controls.test.ts` imports `vitest` (types not in admin tsconfig scope) |
| `pnpm --filter @pom/user build` | **Passed** with `NEXT_DIST_DIR=.next-audit` |
| `pnpm --filter @pom/admin build` | **Passed** with `NEXT_DIST_DIR=.next-audit` |
| Default `apps/user/.next` build | **Failed** — EACCES (directory owned by root from prior Docker run) |
| Routes in build | `/strategy-lab`, `/strategy-lab/[id]`, `/strategy-lab/new`, `/historical-replay`, `/historical-replay/[id]` present in manifest |
| API proxy | `API_INTERNAL_URL` in Dockerfiles; user `next.config` standalone in production |
| Dev API URL in source | Not audited in depth; production relies on server-side proxy to internal API |

**Empty states:** Strategy Lab list handles zero experiments; Historical Replay pages in tree (working tree only until committed).

---

## 9. Tests and builds (executed)

| Command | Result |
|---------|--------|
| `cargo build --release` | **passed** |
| `cargo test --lib` | **425 passed**, 5 ignored, 0 failed |
| `cargo test --test gdsm_strategy_lab` | **3 passed** |
| `cargo test --test gdsm_strategy_lab_batch` | **2 ignored** (no `pommarket_test`) |
| `cargo test --test gdsm_historical_replay` | **1 ignored** |
| `cargo test --test gdsm_historical_replay_analytics` | **1 ignored** |
| `cargo test --test gdsm_historical_replay_backfill` | **1 ignored** |
| `scripts/verify-migration-checksums.sh` | **passed** |
| `scripts/verify-embedded-migrations.sh` | **passed** (head 63) |
| User production build | **passed** (alternate distDir) |
| Admin production build | **passed** (alternate distDir) |

**Not run:** Full `cargo test` integration suite requiring Postgres; capture supervisor DB tests; e2e Playwright.

---

## 10. Backup and rollback plan (recommendations)

### Before deploy

1. **PostgreSQL:** `pg_dump -Fc` (or vendor backup) of `pommarket` **after** quiescing long-running jobs if possible.
2. **Verify restore** on a scratch instance (`pg_restore --create` to empty DB) — never `--clean` on production without approval.
3. **Volume:** `postgres-data` on Coolify/VPS.
4. **CLOB HDD:** Separate bind mount; backup retention policy independent of DB.
5. Record **git SHA** and **image digests** deployed.

### Rollback

| Layer | Action |
|-------|--------|
| Containers | Redeploy previous image tags / previous compose revision |
| DB forward-only | SQLx does not auto-downgrade; **rollback migrations not supported** |
| Irreversible | Applied `0057`–`0063` (new tables/columns); dropping loses metadata |
| Strategy Lab | Experiments can be soft-deleted; replay runs remain addressable by ID |
| Forward-fix | Prefer if migrate partially applied — restore DB from backup rather than editing `_sqlx_migrations` |

---

## 11. Recommended deployment sequence

| Step | Action | Service | Expected | Verify | Stop if |
|------|--------|---------|----------|--------|---------|
| 0 | Confirm git SHA includes **all** migrations 57–63 + backend + UI | — | Single revision | File list / CI | HEAD-only deploy |
| 1 | Backup PostgreSQL | postgres | Dump file | Restore drill | Backup fails |
| 2 | `validate.sh` with prod env | host | Exit 0 | Script output | Secrets invalid |
| 3 | `docker compose -f docker-compose.prod.yml up -d --build` | all | Images built | Build logs | Build fail |
| 4 | Wait **migrate** exit 0 | migrate | Head **63** in `_sqlx_migrations` | `docker compose ps -a migrate` | Non-zero exit |
| 5 | API healthy | api | `GET /health` 200 | curl / logs | Health fail |
| 6 | Worker healthy | worker | Log: `migration_head = 63`, ledger verified | worker logs | Ledger error |
| 7 | User/admin healthy | user, admin | `/health` or `/` | curl via proxy | 5xx |
| 8 | Smoke: login, list historical-replay, create draft Strategy Lab experiment (no live trading) | — | 200 responses | Manual | Auth/CORS errors |

**Version skew:** Do not run step 5–6 with DB at head 63 and worker binary below orchestration code.

---

## 12. Remaining risks

| Risk | Severity |
|------|----------|
| **Release not in git** — deploy from HEAD omits entire feature | **Critical** |
| **Production DB version unknown** | **Critical** until production agent confirms |
| **Integration tests skipped** (no test DB) | **High** |
| **Deployment docs head 51 vs code 63** | **High** (operator error) |
| **Mixed WIP** — capture supervisor + retention in same uncommitted batch | **Medium** (wider blast radius) |
| **Strategy Lab multi-worker race** | **Low** if single worker |
| **HDD / Parquet path missing on host** | **High** — API historical catalog fail-closed; replay worker jobs fail without `resolve_capture_dir`; capture not started from prod compose alone |
| **P3–P6 not shipped** — product expectations vs UI | **Low** (documented phases) |

---

## 13. Production agent checklist (read-only)

1. `SELECT max(version) FROM _sqlx_migrations;` and top 15 rows.
2. Running container images / git SHA on Coolify.
3. `docker compose ps` — single worker replica?
4. API + worker logs: `migration_head`, `migration ledger verified`.
5. Host HDD mounted; API container has prod-compose RO bind + `CLOB_CAPTURE_*` (`bash scripts/clob-capture-hdd-check.sh` on host); smoke historical-data catalog API (not only container env).
6. HTTPS smoke: user login, `/api/v1/historical-replay` (empty list OK).
7. Confirm `CONFIRM_LIVE_TRADING=false`.
8. Disk space for new replay journal/decisions growth.

---

## Verdict

### **NOT READY** for production deployment

**Primary blockers:**

1. **Historical Replay, Strategy Lab, and migrations 57–63 are not committed to `main`.** Production cannot deploy this release from version control until changes are committed, reviewed, and pushed.
2. **Production migration baseline is unknown** — documentation assumes head **51**; workspace head is **63**; committed HEAD is **56**.
3. **PostgreSQL integration tests were not executed** (`pommarket_test` unavailable) — P2 batch, replay worker, analytics reconciliation unverified in CI-like conditions.
4. **Operator docs out of date** (`MIGRATIONS.md`, `PRODUCTION_READINESS.md`) — risk of wrong migrate expectations.

After blockers are addressed (commit, push, update docs, run DB tests, production agent confirms current `_sqlx_migrations`), status may move to **READY FOR PRODUCTION AUDIT** (read-only verification on production) or **READY WITH BLOCKERS** if only minor fixes remain.

**Not recommended:** deploy working tree directly without a tagged commit; run migrate without backup; run new worker before migrate completes; run new API with old worker during Strategy Lab use.

---

*Audit performed without modifying application code, production systems, or secrets. Local artifacts created: `apps/user/.next-audit`, `apps/admin/.next-audit` (build output only).*

---

## Blocker remediation (2026-12-01, local only)

| Blocker | Resolution |
|---------|------------|
| `pommarket_test` unavailable | `docker compose` postgres on **5440**; `ensure-test-databases.sh`; migrate to **v63** |
| Integration tests skipped | Replay, Strategy Lab batch, retention, supervisor reconcile/RLS/race — **passed** with `--ignored --test-threads=1` where needed |
| Admin `tsc` / vitest | `packages/historical-data-ui/tsconfig.json` + `tsconfig.vitest.json`; admin excludes test files |
| Docs head v51 vs code v63 | Updated `MIGRATIONS.md`, `RELEASE_SCOPE_0063.md`, `PRODUCTION_DEPLOYMENT.md`, `PRODUCTION_READINESS.md` |
| Supervisor race flakes | Test hygiene: shared `reset_supervisor`, cleanup after concurrent ops |
| **Uncommitted release tree** | **Still open** — commit/push required before Coolify build from git |

**Re-verdict after remediation:** **READY FOR PRODUCTION AUDIT** (read-only on production) once release is **committed** and operator confirms production `_sqlx_migrations` head.