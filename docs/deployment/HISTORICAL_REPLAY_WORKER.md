# GDSM Historical Replay worker (isolated)

Heavy Parquet replay and `gdsm::step` batches run in **`pom-historical-replay-worker`**, not in `pom-api` or `pom-worker`.

## Flow

```text
User UI → pom-api (CRUD + ready/preflight metadata only)
       → PostgreSQL gdsm_replay_runs (ready/running/…)
       → pom-historical-replay-worker (claim → load tape → run_gdsm_with_records)
```

## Compose (production)

Service: `historical-replay-worker` in `docker-compose.prod.yml`

| Limit | Default | Rationale (≈8 GB VPS) |
|-------|---------|------------------------|
| CPU | 1.0 | Keeps replay off trading worker’s 2 CPUs |
| Memory | 1536 MiB | Large tapes; caps OOM impact |
| `REPLAY_WORKER_DB_MAX_CONNECTIONS` | 3 | Small pool, short transactions |
| `GDSM_REPLAY_MAX_CONCURRENT_JOBS` | 2 | Two heavy jobs max cluster-wide |
| `GDSM_REPLAY_MAX_EVENTS_PER_JOB` | 12 000 000 | Hard stop before full load |

API: 1.5 CPU / 1536 MiB. Trading worker: 2 CPU / 2048 MiB.

## API boundaries

- **`POST …/ready`**: catalog `preflight` + `fingerprint_from_catalog` (no `load_events`).
- **`GET …/datasets?refresh=true`**: schedules background `refresh_catalog`; returns current index immediately (`refresh_scheduled: true`).

## Operations

- Health: `pom-historical-replay-worker --health-check`
- Cutover recreates `api` → `worker` → `historical-replay-worker` (same image digest).
- Stale claims: `GDSM_REPLAY_LOCK_STALE_SECS` (default 120), `FOR UPDATE SKIP LOCKED` claim in `store::claim_run`.

## Local dev

`docker-compose.dev.yml` service `historical-replay-worker` with `docker/dev-replay-worker-watch.sh`.