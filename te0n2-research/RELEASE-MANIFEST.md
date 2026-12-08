# Release manifest — GDSM adaptive + Capture V2

Local validation for this tree passed the checks listed below. This file is not a production image. A dirty tree, a local Docker tag, and `f22e206` are not the release.

The Git commit is the commit that contains this file on `feature/gdsm-adaptive-unpaired`. Confirm it with `git rev-parse HEAD` after the commit. It must not be `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8` and the image revision must not end in `-dirty`.

The GHCR digest is not in this file. Pull-request CI qualifies the backend image and does not publish it. Publishing runs on a push to `main`, or on `workflow_dispatch` with `publish_registry=true`. That dispatch also deploys when `PRODUCTION_DEPLOY_ENABLED` is `true`. This work does not publish and does not deploy.

## Identity

| Item | Value |
|------|--------|
| Branch | `feature/gdsm-adaptive-unpaired` |
| Previous HEAD | `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8` (`WIP`, not the release) |
| Production baseline | `origin/main` `82aa90009dd84bffacbbab9666d894504a6752bb` |
| Migration | `0071_capture_v2_catalog.sql` (additive). `origin/main` stops at `0069`. `0070` is the unpushed parent commit. |
| Live trading | `CONFIRM_LIVE_TRADING` stays `"false"` in compose. Production boot refuses the flag when `ENVIRONMENT=production`. |
| Recorder | `docker-compose.capture.yml` sets `CAPTURE_RECORDER=v2`. Data is under `<capture>/v2`. V1 files are not rewritten. |
| Capture migrations | `POM_SKIP_STARTUP_MIGRATION=true` on the capture service. The API migrates. Capture does not. |
| HDD marker | `CLOB_CAPTURE_MOUNT_GUARD=1`. A missing marker does not create the V2 store. |
| Image | One backend image supplies `pom-api`, `pom-worker`, `pom-clob-capture`, and `pom-historical-replay-worker`. |

## Validation recorded with this commit

| Check | Result |
|-------|--------|
| Capture V2 lib, serial | PASS. 114 passed, then 115 after the unset-budget test. `forced_stop` 2 passed. |
| Capture V2 lib, `--test-threads=8` | PASS. 115 passed, 0 failed, 11.74s. An earlier 8-thread run in the previous session failed once with `owned by another process`. The directory lock is `FD_CLOEXEC`. The recorder does not fork. That failure was not reproduced. |
| Reconnect then a second durable book | PASS. `a_dropped_socket_reconnects_and_both_books_survive_restart`. |
| Replay guard drop, dead pid, retention while replay is active | PASS. |
| Unset `CAPTURE_V2_MAX_BYTES` deletes nothing | PASS. `an_unset_byte_limit_deletes_nothing` (`u64::MAX`). |
| V2 replay through GDSM | PASS. `v2_source` 8 passed. |
| Migration 0071 on disposable Postgres `127.0.0.1:5542` | PASS. Fresh apply, upgrade from 0070 with a V1 segment row kept, current migrator reads the catalog, migrator without `0071` returns an error containing `71` and `missing`, deleting only `_sqlx_migrations.version = 71` lets that migrator boot, re-applying `0071` succeeds. `clob_capture_*` was not dropped. |
| Token watch on disposable Postgres | PASS. `capture_v2_tokens_follow_the_watchlist_and_survive_a_database_outage`, 6.02s. Add, disable, remove, outage is `Unavailable`, recovery returns the remaining tokens. |
| GDSM cash identity | PASS. `cash_identity_holds_across_orders_fills_removal_and_stop`, 4.46s, on `pommarket_disp` at `127.0.0.1:5542`. |
| User `tsc --noEmit` | PASS. |
| Admin `tsc --noEmit` | PASS. |
| User Vitest | PASS. 47 files, 254 tests. |
| Admin unit tests | NOT TESTED. `@pom/admin` has no test script. No placeholder was added. |
| Frontend lint | NOT TESTED. Neither app has a lint script. No empty config was added. |
| Release bins | PASS. `pom-api`, `pom-worker`, `pom-clob-capture`, and `pom-historical-replay-worker` compiled. |
| CI image digest | NOT TESTED until the pull-request run finishes. A local tag is not the release digest. |
| Production | Not touched. Disposable container `pom-rc-pg` only. |

## Known limitations

- An older binary cannot boot after migration `0071` until `DELETE FROM _sqlx_migrations WHERE version = 71`. SQLx returns that error before `pg_advisory_unlock`; the lock drops when the process exits. The `capture_v2_*` tables stay. Do not drop `clob_capture_*`.
- Rolling the API back to a pre-0071 image after `0071` is applied is a maintenance step, not a normal rolling restart. The supported sequence is in `PRODUCTION-DEPLOYMENT-PLAN.md`.
- `status.json` is the recorder diagnostic. There is no metrics exporter.
- A published Docker port does not reset an existing client TCP session promptly. Production capture uses the Compose network host `postgres`.
- Admin tests and frontend lint are not configured.
- Pull-request CI does not publish a GHCR digest.
