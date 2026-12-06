# Production database migrations

POM Market uses **linear SQLx migrations** in `backend/migrations/`. There is **no Alembic** — a single embedded chain; head version is compiled into `pom-api` / `pom-worker` (`embedded_migration_head_version()`).

| Reference | Migration head |
|-----------|----------------|
| **Current code (this repo)** | **v68** (`0068_gdsm_replay_config_idempotency.sql`) |
| **Production (operator must verify)** | Query `_sqlx_migrations` on the server — historically documented as **v51** until first deploy of this release |
| **Prior doc baseline** | v51 = `0051_historical_data_catalog.sql` (GDSM 0048–0049, backtest 0050, catalog 0051; plus 0052–0056 supervisor/watchlist in tree) |

Full release notes for **0057–0063**: [RELEASE_SCOPE_0063.md](RELEASE_SCOPE_0063.md).

**0064–0068** (Historical Replay release) are additive: capture resilience (0064), GDSM selection lifecycle/read (0065/0066), GDSM strategy soft delete (0067) and — new in this release — `0068_gdsm_replay_config_idempotency.sql`, which adds `gdsm_replay_runs.config_fingerprint` plus a partial unique index on `(user_id, config_fingerprint)` for `draft|ready|running|paused`.

Migration **0068 safety**:

- `config_fingerprint` is nullable, so every pre-0068 row has `NULL` and is excluded by the index predicate — **no existing run is deleted, merged or rewritten**.
- A guard block aborts the migration with an actionable message (`user`, fingerprint, duplicate count, remediation `UPDATE`) if active duplicates with the same fingerprint already exist; the migration then leaves the schema untouched.
- Re-applying the file is a no-op (`IF NOT EXISTS`), verified on a database that already contains replay history.
- API and worker images must ship **together**; the new worker/API read `config_fingerprint`, so `migrate` must complete before they start (compose already orders this).


## Design rules

| Rule | Implementation |
|------|----------------|
| One controlled migration step per deploy | `migrate` service in `docker-compose.prod.yml` runs `pom-api --migrate-only` once |
| API/Worker must not race migrations | `POM_SKIP_STARTUP_MIGRATION=true` on api/worker; they **verify** ledger only |
| Re-run safe | SQLx records applied versions; already-applied files are skipped |
| Failure blocks stack | `depends_on: migrate: condition: service_completed_successfully` |
| No auto data wipe | Migrations are forward-only; no `DROP` of user tables without explicit migration |

## First deploy (production operator)

1. Ensure `postgres` volume exists (`postgres-data`).
2. Set `MIGRATION_DATABASE_URL` in `.env` (superuser `pommarket` on service `postgres`).
3. Either:
   - **Coolify / full compose:** `docker compose -f docker-compose.prod.yml up -d` (migrate runs automatically), or
   - **Migrate only:** `bash scripts/deploy/migrate.sh`
4. Confirm migrate container exited **0** (`docker compose … ps -a migrate`).
5. Start or let compose start `api` and `worker`.

## Verify after migrate

```bash
# From host with compose env
docker compose -f docker-compose.prod.yml exec -T postgres \
  psql -U pommarket -d pommarket -c \
  "SELECT version, description, installed_on FROM _sqlx_migrations ORDER BY version DESC LIMIT 5;"
```

After deploying **this** release, expected latest on production: **68** (only once migrate succeeded); verify with the query below before starting api/worker.

```bash
# Binary vs database checksums (local tree)
bash scripts/verify-migration-checksums.sh
bash scripts/verify-embedded-migrations.sh
```

API/worker logs should show `migration ledger verified` and `migration_head = 68` (or the current embedded head).

## Failure handling

- **Migrate exit non-zero:** Do not start api/worker. Fix SQL or restore DB backup; never edit already-applied migration files (checksum mismatch).
- **Checksum mismatch on api start:** Rebuild images from the same git revision as migrations, or restore DB from backup taken before bad deploy.
- **Missing migration on disk but in DB:** Fatal — application refuses to start (`verify_migration_ledger`).

## Local / staging

```bash
cp .env.production.example .env
./scripts/generate-secrets.sh   # fill secrets
COMPOSE_FILE=docker-compose.prod.yml bash scripts/deploy/validate.sh
bash scripts/deploy/migrate.sh
```

Integration tests use **`pommarket_test`** on port **5440** (`scripts/ensure-test-databases.sh`).

## What migrations do **not** include

- HDD mount or capture directories (host bind mount only).
- Polymarket credentials or live trading enablement.

See [PRODUCTION_DEPLOYMENT.md](../PRODUCTION_DEPLOYMENT.md) for full deploy order.