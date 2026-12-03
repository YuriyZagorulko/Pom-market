# Production agent — Postgres connectivity

## Root cause addressed

Operators sometimes paste **container IPv4** from `docker inspect` into `SUPERVISOR_DATABASE_URL` / compose overrides. After Coolify recreates Postgres, that IP dies while the supervisor and capture pools keep stale TCP connections.

## Required config (no production secrets in this package)

| Component | Env file | Host in URL |
|-----------|----------|-------------|
| `pom-clob-capture` | stack `.env` via compose | **`postgres`** on `pom-market_internal` |
| `pom-capture-supervisor` | `~/.config/pommarket/capture-supervisor.env` | **`127.0.0.1`** (loopback publish) or other **stable** host — not inspect IP |

Do **not** move supervisor env to `/etc/pommarket` without updating systemd `EnvironmentFile=`.

## Code behavior

- **`ResilientDbPool`**: periodic ping; on failure replaces pool (closes old connections, new TCP → fresh DNS).
- **`/status`**: `database.reconnects` counter.
- Capture: retries worker transactions after `force_reconnect`.

## Deploy scope

- Install **both** binaries (supervisor host + capture image).
- **Do not** change `docker-compose.capture.yml` HDD UUID/mounts.
- **Do not** restart production Postgres or change Coolify compose unless operator approves loopback publish for supervisor.

## Verification after deploy

1. `sha256sum -c SHA256SUMS`
2. Simulate or wait for brief PG blip: supervisor stays up; `database: degraded` then `ok`; `reconnects` may increment.
3. Capture container logs: no fatal exit on transient DB; Parquet paths unchanged on HDD.