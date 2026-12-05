# GDSM + Historical Replay — deployment readiness (local audit)

**Date:** 2025-12-05  
**Branch:** `feature/gdsm-trading-lifecycle-redesign`  
**HEAD:** `8d29430f6f029a224411b665ede449317c88042d` (0 commits ahead of `origin/main`)  
**Constraints respected:** no commit, push, merge, deploy, or production changes.

---

## A. Deployment verdict

### **READY WITH WARNINGS**

Code path, tests, and capture integration are in good shape for a **manual** backend release + Coolify frontend deploy **after** you commit, push, and run CI. **Production validation on real Netanyahu capture is still an external blocker** (SSH/catalog auth failed in prior read-only probe).

---

## B. Changes made (this audit session only)

| File | Change |
|------|--------|
| `backend/src/historical_backtest/streaming.rs` | Test fixtures call `refresh_catalog` after synthetic/stress tapes (matches production catalog requirement). |
| `backend/src/historical_backtest/execute.rs` | Fix unit test expectations for open-ended `to_ms` overlap (4999 inside [1000,5000] is valid). |
| `apps/user/src/lib/historical-replay-catalog.ts` | Align `periodOverlapsRequest` with backend `catalog_period_overlaps_request` (both bounds for open-ended from/to). |

**Full branch inventory (uncommitted):** see § Branch inventory below — GDSM lifecycle + Historical Replay UI/catalog + `execute.rs` replay engine WIP.

---

## C. Tests — commands and results

From repo root / `backend`:

```bash
export CARGO_TARGET_DIR=/tmp/pom-gdsm-target

# Historical replay + catalog (lib)
cd backend && cargo test --lib historical_backtest
# → 39 passed, 0 failed

cd backend && cargo test --lib historical_backtest::audit::
# → 23 passed, 0 failed

# GDSM lifecycle / sign-off
cargo test --test gdsm_lifecycle_redesign --test gdsm_validation_signoff \
  --test gdsm_replay_lifecycle_compare --test gdsm_lifecycle_persistence --test gdsm_paper_unwind
# → 11 + 11 + 2 + 5 + 7 passed

cargo test --lib gdsm::
# → 168 passed, 1 ignored

# Capture mount / self-healing
cargo test --test capture_self_healing_integration
# → 6 passed, 5 ignored

# Migrations
bash scripts/verify-migration-checksums.sh
# → All applied migrations match files.

# Frontend
export NEXT_DIST_DIR=/tmp/pom-user-next
pnpm --filter @pom/user test          # → 207/207
pnpm --filter @pom/user build          # → OK
```

**Not run / skipped:**

- `gdsm_historical_replay` integration — `ignored, requires local PostgreSQL pommarket_test on port 5440`.
- Full `cargo test` workspace — not executed (time); targeted suites above pass.
- Production SSH capture inspection — blocked (see `docs/qa/NETANYAHU_CAPTURE_READONLY_VERIFICATION.md`).

---

## D. Remaining blockers

### Local code / tests

| Item | Severity |
|------|----------|
| All changes **uncommitted**; branch has **no** commits beyond `8d29430` | Must commit + push before CI deploy |
| `apps/user/tmp/` — accidental Next build output (untracked, ~4k files); exclude from commit | Hygiene |
| `gdsm_historical_replay` DB integration not exercised locally | Run optional before deploy |
| `@pom/user` has no `lint` script | Skill §13: report BLOCKED for lint |

### Production configuration

| Item |
|------|
| API **and** worker need RO bind: host `/mnt/pommarket-clob/market_capture` → `/data/market_capture` |
| `CLOB_CAPTURE_DATA_DIR=/data/market_capture`, `CLOB_CAPTURE_CATALOG_READ_ONLY=1`, mount guard on capture writer |
| `CAPTURE_SUPERVISOR_*` if using UI capture controls |
| Worker must run replay loop (`GDSM_REPLAY_*` limits optional; defaults in code) |
| Unified backend image digest for migrate, api, worker (and capture host separately) |
| `CONFIRM_LIVE_TRADING=false` preserved in compose |

### External data / access

| Item |
|------|
| Netanyahu incident UTC window **not in git** — resolve from production `engine_state` / order audit + 172800s timeout |
| Production capture catalog not read from dev — preflight/replay on real tape **not verified here** |
| Authenticated `historical-replay/preflight` against production required post-deploy |

---

## E. Deployment instructions (recommended sequence)

Per `.cursor/skills/pom-market/SKILL.md` — **do not** rely on Coolify-only rebuild for api/worker; use GitHub Actions when `PRODUCTION_DEPLOY_ENABLED=true`.

1. **Review** uncommitted diff; drop or gitignore `apps/user/tmp/`; commit on feature branch (or merge to `main` after review).
2. **Push** to `origin`; wait for `backend-image.yml` to publish immutable `POM_BACKEND_IMAGE` / digests.
3. **Migrations:** one-shot `migrate` from **same** image as api/worker (no new migration files in this branch — schema unchanged).
4. **Coolify / VPS cutover** (operator): pull qualified digest; `compose up` api, worker; verify RO capture mount on api **and** worker.
5. **Capture host:** ensure HDD mounted, `clob-capture` running if recording; catalog `index.json` current.
6. **Frontend:** deploy `user` app (Coolify rebuild OK for user/admin); env `API_INTERNAL_URL=http://api:4321`.
7. **Do not** enable live trading; GDSM remains paper.

---

## F. Post-deployment verification checklist

1. **API:** `curl -fsS https://pommarket-api.pomvix.com/health` → `status ok`, database true.
2. **Capture HDD (host):** `bash scripts/clob-capture-hdd-check.sh` → `capture hdd ok`.
3. **Catalog (auth):** Admin/user → Historical Data storage/index; or `GET /api/v1/historical-replay/datasets` with session.
4. **Preflight:** Historical Replay UI → select `0x1cea3bf2…54538` → set UTC window from production audit → **preflight must list concrete reasons** if not ready (not silent success).
5. **Replay run:** create → ready → worker picks up; status advances; journal/decisions populate.
6. **Decision audit:** export decisions; confirm `REJECT`/`CANCEL`/`PLACE` trail, not empty on active window.
7. **GDSM lifecycle:** strategy detail shows residual policy, phase, diagnostics; timeout → `ResidualWaiting` / manual review, **not** auto-liquidation when unwind off.
8. **Netanyahu A/B/C:** after capture window resolved, run legacy-like vs wait vs controlled unwind configs on **same** `from_ms`/`to_ms`.

---

## Branch inventory (Phase 1)

### GDSM Trading Lifecycle Redesign

- `backend/src/gdsm/{residual,execution,readiness,analytics}.rs` (new)
- `backend/src/gdsm/{engine,inventory_lifecycle,mod,selection/evaluate,store}.rs`
- `backend/tests/gdsm_{lifecycle_redesign,validation_signoff,replay_lifecycle_compare,lifecycle_persistence,paper_unwind}.rs`
- `apps/user/src/app/gdsm/[id]/page.tsx`, `globals.css`
- `.cursor/skills/gdsm/SKILL.md`, `docs/strategy-lab/GDSM_CONFIG_ALLOWLIST.md`, `strategy_lab/allowlist.rs`

### Historical Replay

- `backend/src/historical_backtest/{execute,mod}.rs` — preflight overlap, pause/resume snapshot indexing, audit trail
- `backend/src/historical_backtest/streaming.rs` — catalog-aware test fixtures
- `apps/user/src/app/historical-replay/page.tsx`, `market-picker.tsx`
- `apps/user/src/lib/historical-replay-catalog.ts` (+ tests)
- `apps/user/src/lib/historical-replay-runs-poll.ts` (+ tests)

### Unrelated / hygiene

- `apps/user/tsconfig.json` — path tweak (review before commit)
- `apps/user/tmp/` — **build artifacts; do not commit**
- `docs/qa/*` — audit reports only

### Migrations

**No new SQL** in working tree — deploy uses existing head through `0067_*`.

---

## Phase 2–4 notes (execution path & capture)

| Concern | Status |
|---------|--------|
| “No overlapping L2 period” | User-facing copy: `No L2 catalog data in the requested time window`; API `preflight` returns `ready: false` + reasons |
| Replay validation “does nothing” | UI `submissionBlockMessage` + preflight gate before create; polling via `historical-replay-runs-poll` |
| Capture RO layout | `resolve_capture_dir` + mount guard; empty/missing catalog → explicit errors, not silent replay |
| `l2_ready` vs window | Preflight checks overlap + gaps + manifest; window can fail while flag true |
| Timeout ≠ liquidation | `WaitForSecondLeg` / `ManualReview`; tests in lifecycle + sign-off |
| Residual / unwind | `residual.rs` + `inventory_lifecycle`; paper unwind only; `unwind_enabled` default false |
| Netanyahu `0x1cea3bf2…` | No hardcoded timestamps; preflight accepts any UTC interval with sufficient catalog overlap |

---

## Production verification disclaimer

**No claim of production verification** in this document — only local/static audit and targeted tests. Real-tape Netanyahu replay remains **operator step** after deploy + capture export/mount.