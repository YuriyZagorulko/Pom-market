# Pre-production readiness — GDSM adaptive + trading lifecycle + Capture V2 (V2 only)

Updated 2026-12-10. Production was not contacted. Every database test ran against disposable PostgreSQL containers: tmpfs, no published ports, CI-literal credentials. The full evidence, including the 29 pre-existing failures, is in `FINAL-RELEASE-READINESS-REPORT.md`.

Capture V1 is permanently retired and its data is deleted. V2 is the only capture architecture and the only replay source. Nothing in this release restores, recreates or falls back to V1.

## Results

| Item | Result |
|------|--------|
| V1 recorder, archive collectors, compose services, `CAPTURE_RECORDER`, `deploy/capture-v2` override | Removed |
| `pom-clob-capture` runs V2 only. Retired V1 subcommands fail with an error | PASS (`capture_v2_isolation`, `mount_guard` tests, `scripts/ci/test-capture-isolation.sh`) |
| Production capture refuses to start without an explicit `CAPTURE_V2_MAX_BYTES` when the mount guard is on | PASS (`production_capture_v2_needs_an_explicit_storage_budget`) |
| Replay, sync backtest, demo and Strategy Lab read Capture V2 only. A V1 source is refused with `V1_RETIRED` | PASS (`historical_replay_integrity_gate`, `gdsm_historical_replay_worker_failure`, lib `v2_source` tests) |
| V2 replay persists the journal, decisions, audit summary and analytics | PASS (`gdsm_historical_replay`, `gdsm_historical_replay_backfill`) |
| V2 replay determinism: same tape, same fingerprint, decision stream and dataset id | PASS (lib `synthetic_v2_replay_is_deterministic_and_records_its_decisions`, `gdsm_strategy_lab_batch`) |
| Replay worker SIGKILL recovery on V2 | See the final report |
| Migration chain 1–70 + 72. 0071 out of chain with its checksum unchanged | PASS (`db.rs` tests, `scripts/verify-embedded-migrations.sh`) |
| DB safety: leases, startup reconciliation, cash isolation, HARD CLOSE, idempotency, restart | PASS (`scripts/test-trading-safety-db.sh` suites; CI job `trading-safety-db`) |
| Capture V2 crate durability suite | See the final report |
| User Vitest and TypeScript | PASS |
| Frontend lint | BLOCKED: `apps/user/package.json` has no `lint` script |
| Production deploy, migration, SSH, HDD, live trading, strategy start | Not done; not authorized |

## Migration

Production applies `0070` and `0072`. Both are additive. Version 71 is never applied. A `main@0069` image cannot boot after `0072` is applied, so the cutover is a maintenance window. See `PRODUCTION-DEPLOYMENT-PLAN.md`.

## Observability

Operators read `<capture>/v2/status.json` for:

- recorder phase and last connection detail;
- last event and last durable sequence;
- reconnects, backoff cap and subscriptions;
- WAL outstanding bytes and dedup pending;
- free bytes, storage bytes and retention removals;
- replay lock.

There is no API metrics exporter.

## Safety

`CONFIRM_LIVE_TRADING` remains false. Capture cannot skip the HDD marker while the mount guard is on, and it will not start without a storage budget. Production recording stays off until the prerequisites in `docs/deployment/CAPTURE_V2_RELEASE.md` are verified.
