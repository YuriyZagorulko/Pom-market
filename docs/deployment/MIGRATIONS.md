# Production database migrations

POM Market uses **linear SQLx migrations** in `backend/migrations/`. There is **no Alembic** — a single embedded chain; head version is compiled into `pom-api` / `pom-worker` (`embedded_migration_head_version()`).

**Current head (repo):** v**51** (`0051_historical_data_catalog.sql`). Includes Historical Data catalog, GDSM (`0048`–`0049`), CLOB capture (`0044`), historical backtest (`0050`).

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

Expected latest: **51**.

```bash
# Binary vs database checksums (local tree)
bash scripts/verify-migration-checksums.sh
bash scripts/verify-embedded-migrations.sh
```

API/worker logs should show `migration ledger verified` and `migration_head = 51` (or current head).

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

## What migrations do **not** include

- HDD mount or capture directories (host bind mount only).
- Polymarket credentials or live trading enablement.

See [PRODUCTION_DEPLOYMENT.md](../PRODUCTION_DEPLOYMENT.md) for full deploy order.