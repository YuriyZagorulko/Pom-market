# Capture Supervisor

The capture supervisor (`pom-capture-supervisor`) is the only component allowed to run Docker Compose for `pom-clob-capture`. The API stores desired state in PostgreSQL and calls the supervisor over HTTP.

## Architecture

- **API** — `POST /api/v1/historical-data/recording/start|stop`, audit, monotonic `supervisor_version`.
- **Supervisor** — HTTP on host, `Bearer CAPTURE_SUPERVISOR_TOKEN`, reconcile every 30s.
- **Docker** — `docker compose --project-directory <repo> --env-file <repo>/.env -p pom-market-capture -f <repo>/docker-compose.capture.yml up -d --no-deps --no-build --pull never clob-capture` (or `stop`). HDD preflight runs before every `up`. `POM_BACKEND_IMAGE` is read from that `.env` on every call and only then from the process environment: the cutover rewrites the repo `.env`, while the supervisor's process environment is fixed when systemd started it. (Before 2026-12-13 the process value won, so a supervisor that kept running across a deploy started the previous release.) There is no capture pin: a leftover `POM_CAPTURE_IMAGE` is ignored and reported on `/status` as `backend_image.stale_capture_pin_ignored`. The supervisor passes the release to compose as both `POM_BACKEND_IMAGE` and `POM_CAPTURE_IMAGE`, so even an older capture compose file starts the release. `/status` `backend_image.expected_image` names that image, and the container is compared with `POM_BACKEND_IMAGE_CONFIG_DIGEST` / `POM_REGISTRY_MANIFEST_DIGEST`. The binary itself ships in the release backend image (`/usr/local/bin/pom-capture-supervisor`); every deploy installs it on the host and restarts the unit. See [deployment/RELEASE_AND_DEPLOY.md](deployment/RELEASE_AND_DEPLOY.md#no-capture-pin).

## systemd

Install `deploy/pom-capture-supervisor.service`. It starts after Docker, uses `Restart=always`, and loads env from `/etc/pommarket/capture-supervisor.env` (no secrets in git).

## Required environment

| Variable | Role |
|----------|------|
| `CAPTURE_SUPERVISOR_TOKEN` | Shared secret (API + supervisor) |
| `CAPTURE_SUPERVISOR_BIND` | Default `127.0.0.1:9471`. One address or a comma-separated list, e.g. `127.0.0.1:9471,172.17.0.1:9471` (loopback for host tools plus the docker bridge gateway for the API container). Production uses `127.0.0.1:9471,<docker bridge gateway>:9471` (the gateway of the network the API uses — `10.0.8.1` in the current Coolify project), never a wildcard. A wildcard (`0.0.0.0`, `[::]`) is accepted but logged as a warning and reported by `check-production-env.sh`: it exposes the supervisor on every interface |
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

- Supervisor: `GET /health` (open; process, database and reconcile state only) and `GET /status` (Bearer token required since 2026-12-13, like `/reconcile`, `/start`, `/stop`; the token is compared in constant time).
- `/status` `capture.recorder` is the Capture V2 recorder state read from `<CLOB_CAPTURE_HOST_DATA>/v2/status.json` and the container state (`capture_v2::status::assess`): `state` is one of `starting`, `running`, `stopping`, `stopped`, `error`, `degraded`, with `phase`, `reason`, `heartbeat_age_ms` and `message_age_ms`. A live phase with a stale heartbeat (> 45 s) or a stopped container is `error`, never `running`. `capture.database_health` is the `clob_capture_health` copy for comparison.
- `/status` `backend_image`: `expected_config_digest` and `expected_manifest_digest` are read from the repo `.env` on every request (`expected_source`). The running container matches when its image equals either digest; `matched_by` says which (`config_digest` on the classic image store, `manifest_digest` on the containerd image store, where `docker inspect` reports the manifest digest). `digest_mismatch` is true only when the running image is neither.
- Scripts never put the token in argv: `scripts/deploy/verify-capture-supervisor-image.sh` passes the header to `curl --config -` on stdin.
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

**Health row source.** `pom-clob-capture` copies the recorder's `status.json` into `clob_capture_health` every 5 s (`clob_capture::health_from_v2_status`) and once more after the recorder returns. `last_heartbeat_at` is the recorder's own heartbeat (`updated_ms`), so a hung recorder ages into "not running". At each session start the row is reset (`session_start_health`), so counters left by an older recorder do not survive. `events_today` counts this recorder process since 00:00 UTC; `parquet_bytes` is the V2 store size (refreshed every 60 s).

**Recording state** (API `recording_state`, Admin "Recording state"): `starting`, `running`, `stopping`, `stopped`, `error`, `degraded`. A live recorder without a market frame for 120 s is `degraded`.

**Store compatibility after a capture upgrade.** A V2 store written by a capture build before the recorder/status fix (2026-12-13, `7cd4fcf`) can make a newer recorder stop at `phase=starting`, `detail=opening store`, with a stale heartbeat and supervisor `capture.recorder.state=error`, while its container stays up. Do **not** delete the store and do **not** treat the running container as healthy. Preserve the old store and start a fresh one:

1. `systemctl --user stop pom-capture-supervisor`; `docker stop` the `clob-capture` container.
2. `mv <capture>/v2 <capture>/v2-<old-build>-<UTC>` — the old parquet, catalog, committed ids and dedup stay in place.
3. Create an empty `v2` owned by the capture user, start the container, start the supervisor.
4. Verify `status.json` `phase=running` with a fresh heartbeat and a new parquet; then the supervisor `/status` `capture.recorder.state=running`.

The old store remains for replay or investigation; it is not the active store. The deploy's component table fails on a recorder error, so a hung recorder cannot be recorded as a successful deploy.

**Recording phase** (`recording_active` in Admin) uses:

- `degraded` on the health row (open WebSocket gap or parse errors, updated on each progress tick)
- **Open** rows in `clob_capture_gaps` (`ended_at IS NULL`)
- Fresh heartbeat, live connection, and subscription targets

Status API also returns `open_gaps` (open gap rows) alongside `gap_count` (lifetime). Do not TRUNCATE gap tables to “fix” the UI; fix the underlying connection or parser issue instead.