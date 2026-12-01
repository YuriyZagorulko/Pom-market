# Release scope — migrations 57–63 (code head v63)

**Purpose:** Describes what this release adds locally. **Does not imply production has applied these migrations.** Confirm production head via `_sqlx_migrations` before deploy.

| Head | Item |
|------|------|
| **Production (unknown until verified)** | Documented baseline historically **v51**; may be v52–v56 if a partial deploy occurred |
| **Current code (embedded)** | **v63** — `embedded_migration_head_version()` in api/worker |

## Feature scope in this release

| Component | Status |
|-----------|--------|
| Watchlist retention (0057) | In release |
| Capture supervisor reconcile fn (0058) | In release |
| GDSM Historical Replay (0059–0061) | In release |
| Decision audit trail | In release |
| Analytics snapshot API | In release |
| Strategy Lab P1 (0062) | In release |
| Strategy Lab P2 batch/cancel (0063) | In release |
| Strategy Lab P3–P6 (comparison, charts, grid, robustness) | **Not implemented** |

## Migrations summary and rollback notes

SQLx migrations are **forward-only**. Rollback = restore PostgreSQL backup; manual `DROP` is discouraged on production.

| Ver | File | What it does | Rollback / risk |
|-----|------|--------------|-----------------|
| 57 | `0057_historical_watchlist_retention.sql` | Retention columns on `clob_capture_watchlist`; `clob_capture_retention_runs` + RLS | Drop table/columns loses retention audit journal only |
| 58 | `0058_capture_supervisor_reconcile.sql` | `capture_supervisor_note_reconcile()` SECURITY DEFINER | `DROP FUNCTION`; worker reconcile metadata updates revert to blocked path when capture enabled |
| 59 | `0059_gdsm_historical_replay.sql` | `gdsm_replay_runs`, `gdsm_replay_journal` + RLS | DROP removes replay history (large data loss if used) |
| 60 | `0060_gdsm_replay_decisions.sql` | `gdsm_replay_decisions`, `audit_summary` on runs | CASCADE drops decisions with runs |
| 61 | `0061_gdsm_replay_analytics.sql` | `analytics_report` column | Column drop loses precomputed analytics (rebuildable from decisions) |
| 62 | `0062_gdsm_strategy_lab.sql` | Experiments + variants tables, RLS, soft delete | DROP loses experiment metadata; **replay runs retained** by design |
| 63 | `0063_strategy_lab_batch_status.sql` | `cancel_requested` in status check | Reverting constraint requires new migration if status values exist |

**Lock risk:** 63 drops/recreates check constraint (metadata lock, brief). 59–62 create tables/indexes (standard DDL). No intentional full-table rewrite on large prod tables in this range.

## Deploy order (mandatory)

1. **Backup** verified PostgreSQL dump.
2. **migrate** one-shot to head **63** (exit 0).
3. **api + worker** same image/git SHA (ledger verify head 63).
4. **user + admin** frontends (new routes: `/historical-replay`, `/strategy-lab`).

**Do not** run new worker before migrate. **Do not** run old worker with Strategy Lab experiments queued.

## Post-deploy verification

```bash
# Expected latest row: version 63 (only after successful deploy — not before)
docker compose -f docker-compose.prod.yml exec -T postgres \
  psql -U pommarket -d pommarket -c \
  "SELECT version, description FROM _sqlx_migrations ORDER BY version DESC LIMIT 5;"
```

API/worker logs: `migration_head = 63`, `migration ledger verified`.

User smoke: login, list `/api/v1/historical-replay`, Strategy Lab list/create draft (no live trading).

## Local integration database

```bash
bash scripts/ensure-test-databases.sh   # pommarket_test on 127.0.0.1:5440
# export MIGRATION_DATABASE_URL=.../pommarket_test (see scripts/test-integration.sh)
cd backend && cargo run --release --bin pom-api -- --migrate-only
```

Re-running `--migrate-only` is idempotent (skipped versions).

See also [MIGRATIONS.md](MIGRATIONS.md), [PRODUCTION_DEPLOYMENT.md](../PRODUCTION_DEPLOYMENT.md).