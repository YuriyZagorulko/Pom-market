# Deploy — Postgres-stable capture (no production run by agent)

1. On capture host: `cd deploy/capture-postgres-dns` (from repo or `git archive`) && `sha256sum -c SHA256SUMS`
2. **Config first** — read `docs/deployment/CAPTURE_POSTGRES_CONNECTIVITY.md` (in repo) or `PRODUCTION_AGENT.md` here:
   - Capture container `.env`: `WORKER_DATABASE_URL=...@postgres:5432/pommarket` (never container IP)
   - Supervisor host: `SUPERVISOR_DATABASE_URL=...@127.0.0.1:5432/...` when Postgres published to loopback, or approved stable host
3. Merge optional tuning into supervisor env and capture `.env`:
   - `CLOB_CAPTURE_DB_RETRY_MAX_SECS=60` (capture container)
   - existing `CAPTURE_SUPERVISOR_DB_*` on supervisor
4. Backup `/usr/local/bin/pom-capture-supervisor` and install new binary.
5. Rebuild/load `pom-market-api:prod` with new `pom-clob-capture` (same image as capture compose).
6. `systemctl restart pom-capture-supervisor` — **do not** roll main API/worker stack unless required.
7. Verify: `GET /health` → `database_reconnects`; `GET /status` → `database.status`; recording phase after HDD OK.
8. Rollback: restore `.bak` binaries and prior image tag (`ROLLBACK.md` in prior package applies).