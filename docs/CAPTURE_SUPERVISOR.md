# Capture Supervisor

The capture supervisor (`pom-capture-supervisor`) is the only component allowed to run Docker Compose for `pom-clob-capture`. The API stores desired state in PostgreSQL and calls the supervisor over HTTP.

## Architecture

- **API** — `POST /api/v1/historical-data/recording/start|stop`, audit, monotonic `supervisor_version`.
- **Supervisor** — HTTP on host, `Bearer CAPTURE_SUPERVISOR_TOKEN`, reconcile every 30s.
- **Docker** — `docker compose --project-directory <repo> --env-file <repo>/.env -p pom-market-capture -f <repo>/docker-compose.capture.yml up -d --no-deps --no-build --pull never clob-capture` (or `stop`). HDD preflight runs before every `up`. `POM_BACKEND_IMAGE` comes from the process environment or that `.env`.

## systemd

Install `deploy/pom-capture-supervisor.service`. It starts after Docker, uses `Restart=always`, and loads env from `/etc/pommarket/capture-supervisor.env` (no secrets in git).

## Required environment

| Variable | Role |
|----------|------|
| `CAPTURE_SUPERVISOR_TOKEN` | Shared secret (API + supervisor) |
| `CAPTURE_SUPERVISOR_BIND` | Default `127.0.0.1:9471` |
| `WORKER_DATABASE_URL` or `SUPERVISOR_DATABASE_URL` | Postgres (worker role) |
| `CAPTURE_REPO_ROOT` | Repo root containing `docker-compose.capture.yml` |
| `CLOB_CAPTURE_DISK_UUID` | Expected HDD UUID |
| `CLOB_CAPTURE_HOST_MOUNT` | Host mount path |
| `CLOB_CAPTURE_HOST_DATA` | Data dir on HDD |
| `CAPTURE_HDD_CHECK_SCRIPT` | Optional; `scripts/clob-capture-hdd-check.sh` |
| `CAPTURE_SUPERVISOR_URL` | On API host; e.g. `http://127.0.0.1:9471` |
| `CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS` | On API host; production ≥ **600** (code default 120). `CAPTURE_SUPERVISOR_URL`, `CAPTURE_SUPERVISOR_TOKEN` and this timeout are checked by every production deploy (`scripts/deploy/check-production-env.sh`) |

## HDD check

Before every `up`, supervisor runs HDD preflight (script or `findmnt` + marker `.pommarket_hdd_mounted`). On failure it does **not** create dirs on root disk; desired stays `running` and reconcile retries.

## Admin workflow

1. Import markets and enable per-market recording.
2. **Start recording** in Admin UI → desired `running`, supervisor starts container.
3. Confirm phase `recording_active` (not merely container running).
4. **Stop recording** → graceful `docker compose stop -t 25`.

## Recovery after reboot

- `supervisor_desired = running` → supervisor starts capture after HDD OK.
- `supervisor_desired = stopped` → supervisor ensures container is stopped.

## Diagnostics

- Supervisor: `GET /health`, `GET /status` (with Bearer token).
- DB: `clob_capture_settings.supervisor_*` columns.
- Audit: `historical_data_audit` actions `recording_*`.

## Local dev

Do not run live capture against production HDD.

1. Set `CAPTURE_SUPERVISOR_TOKEN` (and optional `CAPTURE_SUPERVISOR_URL`) in `.env`.
2. Ensure `docker-compose.dev.yml` is used so the API has `CAPTURE_SUPERVISOR_URL=http://host.docker.internal:9471`.
3. On the **host**: `./scripts/run-capture-supervisor-dev.sh` (uses `docker-compose.capture.dev.yml`, `CLOB_CAPTURE_MOUNT_GUARD=0`, shared `capture-data-dev` volume). Keep this running across reboots (systemd user unit or `deploy/pom-capture-supervisor.service` on servers).
4. Recreate the **api** container after changing supervisor env vars.
5. In Admin: import markets (recording enabled by default), then **Start recording** once. With `supervisor_desired = running`, supervisor reconcile (every 30s) and `restart: unless-stopped` on the capture service restore the container after Docker restarts.

Optional: `CAPTURE_RECORDING_RESUME_WAIT_SECS` (default `8`) limits how long a duplicate **Start** waits when desired state is already `running`.

Without supervisor env on the API, start/stop returns **503** with a clear message; status shows `supervisor_configured: false`.

For API-only tests, omit `CAPTURE_SUPERVISOR_URL` — supervisor is mocked in tests.

## Recording health vs history

`clob_capture_health.gap_count` is a **lifetime** counter (reconnect events and segment gaps). It is exposed for diagnostics and backtest quality; it does not by itself mean capture is broken today.

**Recording phase** (`recording_active` in Admin) uses:

- `degraded` on the health row (open WebSocket gap or parse errors, updated on each progress tick)
- **Open** rows in `clob_capture_gaps` (`ended_at IS NULL`)
- Fresh heartbeat, live connection, and subscription targets

Status API also returns `open_gaps` (open gap rows) alongside `gap_count` (lifetime). Do not TRUNCATE gap tables to “fix” the UI; fix the underlying connection or parser issue instead.