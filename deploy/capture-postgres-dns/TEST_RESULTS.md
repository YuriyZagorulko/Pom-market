# Test results — capture Postgres DNS / pool resilience

Built from tree at commit in **`MANIFEST.json`** (`git_sha`). Regenerate via `./scripts/deploy/build-capture-postgres-dns.sh`.

| Suite | Result | Notes |
|-------|--------|-------|
| `capture_postgres_resilience` | **3 passed, 1 ignored** | `resilient_pool_reconnects_after_close` needs Postgres |
| `capture_postgres_resilience` (`--include-ignored`) | **4 passed** (verified 2026-12-03) | local `pommarket_test` |
| `capture_supervisor_resilience` | **3 passed** | |
| `capture_self_healing_integration` | **6 passed, 5 ignored** | PG tests ignored without DB |
| `capture_fault_tolerance` | **5 passed** | |
| `capture_supervisor_unit` | **9 passed** | |
| `db_resilience` (lib unit) | **4 passed** | host stability warning, transient errors |

## Scenario coverage (manual / staging)

| # | Scenario | Automated | Notes |
|---|----------|-----------|-------|
| 1 | Normal startup | partial | unit + integration mocks |
| 2 | Postgres temporarily down | partial | supervisor startup retry + pool watchdog |
| 3 | Postgres recreated (new IP) | **config + pool replace** | use `@postgres:5432` or `127.0.0.1`, not inspect IP |
| 4 | Stale DNS / old TCP | **pool `close` + reconnect** | new `ResilientDbPool` |
| 5 | Long outage then recovery | partial | watchdog loops `force_reconnect` |
| 6 | Capture crash | existing | supervisor reconcile |
| 7 | Supervisor restarts capture | existing | mutex reconcile tests |
| 8 | Docker / supervisor restart | ops | `Restart=always` |
| 9 | Parquet integrity after DB flap | partial | `parquet_crash_tmp` + no duplicate writers |

**Not automated in CI:** full Coolify Postgres recreate with live Parquet writer (requires staging Docker ops — out of scope for local agent).