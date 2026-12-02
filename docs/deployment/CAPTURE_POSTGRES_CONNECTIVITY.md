# Capture & Supervisor — PostgreSQL connectivity (Coolify / Docker)

## Problem

Coolify can **recreate** the Postgres container. A new container gets a **new IP** on the bridge network. If `WORKER_DATABASE_URL` or `SUPERVISOR_DATABASE_URL` embeds that IP (from `docker inspect`), Capture or Supervisor stops until an operator edits env.

## Stable hostnames (required)

| Component | Where it runs | Recommended host in URL |
|-----------|----------------|-------------------------|
| `pom-clob-capture` | Docker on `pom-market_internal` | **`postgres:5432`** (Compose service name) |
| `pom-api` / `pom-worker` | Same network | **`postgres:5432`** (see `.env.production.example`) |
| `pom-capture-supervisor` | **Host** (systemd) | **Not** a container IP — see below |

Docker embedded DNS resolves `postgres` to the current container on every **new** TCP connection. Pool **replacement** in supervisor/capture (see `db_resilience::ResilientDbPool`) closes stale connections and opens fresh ones after Postgres returns.

### Capture compose

`docker-compose.capture.yml` attaches `clob-capture` to external network `pom-market_internal`. The stack `.env` loaded by compose must keep:

```bash
WORKER_DATABASE_URL=postgres://pommarket_worker:…@postgres:5432/pommarket
```

Do **not** override with a literal `172.x.x.x` address.

### Supervisor on the host

The host OS does **not** resolve `postgres` unless you add routing. Pick one:

1. **Loopback publish (recommended)** — expose Postgres only on the host loopback (Coolify / compose overlay, not committed unless approved):

   ```yaml
   services:
     postgres:
       ports:
         - "127.0.0.1:5432:5432"
   ```

   Then `SUPERVISOR_DATABASE_URL=postgres://pommarket_worker:…@127.0.0.1:5432/pommarket` in `capture-supervisor.env`. Port forward survives container IP changes.

2. **Same Docker network** — run a tiny “connector” or use `docker run --network pom-market_internal` for diagnostics; supervisor binary on bare metal still needs (1) or a proxy.

3. **Never** paste `docker inspect` `IPAddress` into env.

At startup, binaries log a **warning** if the URL host looks like a raw IPv4 (except `127.0.0.1`).

## Runtime resilience (code)

| Mechanism | Supervisor | Capture |
|-----------|------------|---------|
| Startup wait with backoff | yes (`wait_for_pool`) | yes |
| Background pool watchdog (5s ping) | yes | yes |
| Replace pool on failure (re-DNS) | yes | yes |
| Worker transactions retry | via reconcile + HTTP | `begin_worker_tx` |
| Process exit on transient PG | **no** | **no** (main loop retries) |

Env tuning (optional):

```bash
CAPTURE_SUPERVISOR_DB_RETRY_MAX_SECS=60
CAPTURE_SUPERVISOR_DB_ACQUIRE_TIMEOUT_SECS=30
CAPTURE_SUPERVISOR_DB_MAX_CONNECTIONS=5

CLOB_CAPTURE_DB_RETRY_MAX_SECS=60
CLOB_CAPTURE_DB_ACQUIRE_TIMEOUT_SECS=30
CLOB_CAPTURE_DB_MAX_CONNECTIONS=5
```

## Verification

From a container on `pom-market_internal`:

```bash
docker run --rm --network pom-market_internal curlimages/curl:8.5.0 -sS "http://api:4321/health"
# Pg from capture container:
docker compose -f docker-compose.capture.yml exec clob-capture sh -c 'echo ok'
```

Supervisor: `GET /status` → `database.status`, `database.reconnects` increases after an outage if pools were recycled.

## Production agent

- Merge env on **`~/.config/pommarket/capture-supervisor.env`** (or path in systemd unit) — do not move file without updating `EnvironmentFile=`.
- Replace any **IPv4 literal** in `SUPERVISOR_DATABASE_URL` with `127.0.0.1` (published) or approved stable hostname.
- Capture image deploy: ensure **compose `.env`** still uses `@postgres:5432`.
- Do **not** restart the main API stack when only updating capture binaries/image.