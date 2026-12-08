# Production deployment plan — GDSM adaptive + Capture V2

Documentation only. Do not run this plan from the release-candidate task. No production SSH, database, migration, container restart, HDD access, Coolify change, or live trading.

## Why this is a maintenance window

Migration `0071_capture_v2_catalog.sql` only adds `capture_v2_*` tables and indexes. It does not alter `clob_capture_*`.

SQLx 0.8 refuses to boot when `_sqlx_migrations` contains a version the binary does not contain (`VersionMissing`). That was reproduced on disposable Postgres at `127.0.0.1:5542`:

- A migrator with files through `0070` applied, a `clob_capture_segments` row was inserted, then the current binary applied `0071`. The row and its path stayed.
- The `0070` migrator then failed. The error text contained `71` and `missing`.
- `DELETE FROM _sqlx_migrations WHERE version = 71` lets the older migrator boot. `capture_v2_*` and `clob_capture_*` remain.
- The current binary can apply `0071` again (`CREATE TABLE IF NOT EXISTS`).

A normal rolling restart that puts a pre-0071 image onto a database that already has version 71 will not boot. Take the API and worker down, migrate with the new image, and start the new image. Do not start the old image after `0071` unless the version 71 ledger row has been removed on purpose.

SQLx takes `pg_advisory_lock` and, on `VersionMissing`, returns before `pg_advisory_unlock`. The lock is session-scoped and disappears when that process exits. Close or restart the failed process before the next migrator runs.

## Order

1. Human review of the pull request. Do not bypass branch protection.
2. Merge to `main` only after the required checks pass.
3. Let `.github/workflows/backend-image.yml` qualify and, when `PRODUCTION_DEPLOY_ENABLED` is set, publish. Do not dispatch `publish_registry=true` while that variable is `true` unless the operator intends to deploy. A dispatch with `publish_registry=true` can deploy.
4. Record the GHCR digest. `org.opencontainers.image.revision` must equal the merged commit. Reject a tag named `latest`, `prod`, or any label ending in `-dirty`.
5. Back up the production database.
6. Confirm the HDD marker `.pommarket_hdd_mounted` is already present. Capture startup must not create the store without it.
7. Stop the API and worker. Leave capture stopped until the new image is the one that will run.
8. Start the new API so it applies `0071`. Confirm `_sqlx_migrations` has version 71 and `capture_v2_sessions` exists. Confirm `clob_capture_segments` count is not lower.
9. Start the worker on the same image digest.
10. Start capture from `docker-compose.capture.yml` with `POM_BACKEND_IMAGE` set to that digest. `CAPTURE_RECORDER=v2`, `POM_SKIP_STARTUP_MIGRATION=true`, `CONFIRM_LIVE_TRADING=false`, `CLOB_CAPTURE_MOUNT_GUARD=1`. Capture must not migrate.
11. New files appear only under `<capture>/v2`. V1 files stay as they are.
12. Leave `CAPTURE_V2_MAX_BYTES` unset unless an operator has chosen a byte budget. Unset means retention deletes nothing.
13. Leave `CAPTURE_V2_TOKENS` unset so the recorder reads the database watchlist. A database outage must not replace that list with an empty subscription.
14. Do not start a GDSM strategy from this plan. An operator starts paper trading separately. `CONFIRM_LIVE_TRADING` stays false.

## Rollback

- Before `0071` is applied: start the previous image.
- After `0071` is applied: stay on the new image, or stop the new processes and delete only `_sqlx_migrations` version 71, then start the previous image. Do not drop `capture_v2_*` or `clob_capture_*`.

## Checks after start

- `clob_capture_segments` count is not lower than the backup.
- New seals are under `market_capture/v2`.
- `<capture>/v2/status.json` shows phase, reconnects, last event, last durable sequence, WAL and dedup backlog, free and used bytes, retention, and replay lock.
- GDSM cash identity, when a paper strategy is later started: `available + reserved + invested = bankroll` within `0.0000001`, and reserved cash equals live order reserves.
