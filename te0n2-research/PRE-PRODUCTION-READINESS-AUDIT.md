# Pre-production readiness — GDSM adaptive + Capture V2

Date: 2026-12-08. Production was not contacted. Disposable Postgres was `pom-rc-pg` on `127.0.0.1:5542` only.

Overall: **NOT READY FOR PRODUCTION** until GitHub Actions publishes an immutable image whose revision label equals the commit that contains this work, and a human approves the merge. Local blockers that could be fixed here were fixed and retested. The missing production digest is a release gate, not a hidden test failure.

## Results

| Item | Result |
|------|--------|
| Reconnect delivers a second durable market event | PASS |
| Token watch on PostgreSQL, including outage and recovery | PASS |
| Migration 0071 fresh, upgrade, old migrator, ledger rollback, re-apply | PASS |
| Capture V2 durability suite, serial and 8 threads | PASS |
| Directory lock `FD_CLOEXEC` | PASS |
| Earlier 8-thread `owned by another process` | Not reproduced. Harness fork/exec window. Not a recorder defect. |
| GDSM cash identity and market isolation on PostgreSQL | PASS |
| V2 replay matches through `run_gdsm_v2`; no V1 fallback in that path | PASS |
| Retention: unset budget deletes nothing; live replay pid protects seals; dead pid does not | PASS |
| `status.json` operational fields | PASS, read by the reconnect test |
| User and admin TypeScript | PASS |
| User Vitest | PASS, 47 files, 254 tests |
| Admin tests | NOT TESTED. No test script. |
| Frontend lint | NOT TESTED. No lint script. |
| Host `next build` | NOT TESTED. `apps/user/.next` is root-owned. It was not chowned. |
| CI image digest | BLOCKED until the pull-request run, and unpublished until `main` or an explicit dispatch that does not deploy |
| Production deploy, migration, SSH, HDD, live trading, strategy start | Not done |

## Migration

A pre-0071 binary fails startup after version 71 is in `_sqlx_migrations`. The tested recovery is to remove that ledger row and leave both table families, or to stay on the new binary and re-apply `0071`. See `PRODUCTION-DEPLOYMENT-PLAN.md`.

## Observability

Operators read `<capture>/v2/status.json` for recorder phase, last connection detail, last event, last durable sequence, reconnects, backoff cap, subscriptions, WAL outstanding bytes, dedup pending, free bytes, storage bytes, retention removals, and replay lock. There is no API metrics exporter. GDSM removal rollback is the log line `gdsm market removal rolled back; orders were not cancelled`.

## Safety

`CONFIRM_LIVE_TRADING` remains false. Capture cannot skip the HDD marker while the mount guard is on. Tests used temporary directories and `127.0.0.1:5542`. No production data directory was used.
