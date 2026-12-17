# Production deployment plan — GDSM adaptive + trading lifecycle + Capture V2 (V2 only)

Documentation only. Do not run this plan from a coding task. Do not use it for production SSH, database access, migrations, container restarts, HDD access, Coolify changes, or live trading without an explicit operator decision.

Capture V1 is permanently retired. Its data has already been deleted. This release contains no V1 recorder, no V1 fallback and no compatibility layer. Capture V2 (`<capture>/v2`) is the only system of record. See `docs/deployment/CAPTURE_V2_RELEASE.md` for how capture is enforced and activated.

## Migrations in this release

`origin/main` stops at `0069`. This release adds:

| Version | File | Kind |
|---------|------|------|
| 0070 | `backend/migrations/0070_historical_replay_pagination.sql` | additive index |
| 0072 | `backend/migrations/0072_trading_lifecycle.sql` | additive columns and tables (trading lifecycle, capital protection) |

Version 71 (`0071_capture_v2_catalog.sql`) is **not** in the startup chain. It lives in `backend/migrations-capture-v2/` with its bytes unchanged. Capture V2 keeps its catalog on disk, so no code reads those tables. Startup checks the checksum of 0071 only if a database ledger already records it (development or test databases that applied it before it left the chain). It is never applied. The production ledger must not contain version 71. Do not apply it.

SQLx refuses to boot when `_sqlx_migrations` contains a version the binary does not know (`VersionMissing`). After this release migrates, an image built from `main@0069` will not boot against the database. That makes the cutover a maintenance window, not a rolling restart.

## Order

1. Human review of PR #3. Do not bypass branch protection.
2. Merge to `main` only after the required checks pass. These include `gdsm-selection-db` and the `trading-safety-db` job.
3. Let `.github/workflows/backend-image.yml` qualify the image and publish it. Do not dispatch `publish_registry=true` while `PRODUCTION_DEPLOY_ENABLED` is `true` unless you intend to deploy.
4. Record the GHCR digest. `org.opencontainers.image.revision` must equal the merged commit. Reject `latest`, `prod`, and any `-dirty` label.
5. Back up the production database (`scripts/deploy/backup.sh`).
6. Stop the API and worker.
7. Run the one-shot migrate with the new image. Then confirm:
   - `_sqlx_migrations` has versions 70 and 72;
   - version 71 is absent;
   - the `account_trading_runtime` table exists.
8. Start the API and the worker on the same image digest. Then confirm:
   - the worker holds its lease;
   - startup reconciliation has logged every account;
   - `CONFIRM_LIVE_TRADING=false`.
9. Leave capture stopped. Activate it separately, only after every prerequisite in `docs/deployment/CAPTURE_V2_RELEASE.md` is verified:
   - the HDD marker is present;
   - uid 65534 has write access;
   - `CAPTURE_V2_MAX_BYTES` is set;
   - capture is enabled.
10. Do not start a GDSM strategy from this plan. An operator starts paper trading separately. Live trading stays disabled.

## Rollback

- **Before step 7:** start the previous image.
- **After step 7:** stay on the new image. The migrations are additive. To return to `main@0069`, stop the new processes and restore the database backup from step 5, then start the previous image. `docs/deployment/0072_trading_lifecycle_rollback.sql` documents the reverse of 0072. Run it only as part of an approved, reviewed rollback. Do not edit `_sqlx_migrations` by hand otherwise.
- **Capture:** stopping the capture container leaves the sealed V2 files in place. Nothing falls back to V1.

## Checks after start

- API `/health` reports `"status":"ok"`. The fleet digest matches the release manifest (`scripts/deploy/verify-backend-fleet-digest.sh`).
- The worker lease is held by exactly one instance, and startup reconciliation completed.
- GDSM cash identity for any later paper strategy: `available + reserved + invested = bankroll` within `0.0000001`, and reserved cash equals live order reserves.
- After capture activation:
  - `<capture>/v2/status.json` phase is not `failed`, `disk_full` or `ingest_error`;
  - new seals appear under `<capture>/v2`;
  - nothing is written outside it.
