# CLOB catalog storage — Coolify / production API

Single compose file: **`docker-compose.prod.yml`**. Coolify must **not** use a second compose overlay for catalog access.

Capture (writable WebSocket recorder) and Capture Supervisor stay on **`docker-compose.capture.yml`** and operator scripts — they are **not** started by Coolify.

## Architecture

| Component | Compose / start | HDD access |
|-----------|-----------------|------------|
| **api** | `docker-compose.prod.yml` | Bind `/mnt/pommarket-clob/market_capture` → `/data/market_capture` **read-only** |
| **worker** | same prod file | **No** capture bind (by design) |
| **clob-capture** | `docker-compose.capture.yml` + `scripts/clob-capture-up.sh` | **Read-write**, mount guard + write probe |
| **postgres** | prod file | Unchanged; catalog metadata in DB, Parquet on HDD |

### API environment (in compose)

| Variable | Value | Role |
|----------|-------|------|
| `CLOB_CAPTURE_DATA_DIR` | `/data/market_capture` | Parquet root inside container |
| `CLOB_CAPTURE_MOUNT_GUARD` | `1` | Fail-closed mount / marker / ext4 / UUID |
| `CLOB_CAPTURE_CATALOG_READ_ONLY` | `1` | Skip write probe; API must not mutate segments |
| `CLOB_CAPTURE_DISK_UUID` | `2074496e-f50e-431a-a74d-1abe609ee656` (override via env) | Production Seagate disk |
| `CLOB_CAPTURE_HOST_DATA` | `/mnt/pommarket-clob/market_capture` (host override) | Bind source on VPS |

Compose also bind-mounts **`/dev/disk/by-uuid`** (read-only) so `mount_guard.rs` can confirm the visible block device.

### Production disk (host)

| Item | Value |
|------|--------|
| UUID | `2074496e-f50e-431a-a74d-1abe609ee656` |
| Mount | `/mnt/pommarket-clob` |
| Data | `/mnt/pommarket-clob/market_capture` |
| Marker | `/mnt/pommarket-clob/market_capture/.pommarket_hdd_mounted` |

Use **fstab by UUID**, not `/dev/sdX`.

`bind.create_host_path: false` — Compose will **not** create an empty directory on root disk if the HDD is missing (deploy/bind fails instead of silent wrong storage).

## Fail-closed behaviour

Implemented in `backend/src/clob_capture/mount_guard.rs`:

1. Data directory must exist and (when guard on) be a **mount point**.
2. Marker file `.pommarket_hdd_mounted` required.
3. Filesystem type **ext4**.
4. UUID symlink must match mounted block device.
5. With `CATALOG_READ_ONLY=1`, **write probe is skipped** after the checks above (read-only bind is valid).

Historical Data / replay routes call `resolve_capture_dir` when reading Parquet; bad mount → API error for those operations, not unguarded SSD paths.

## Worker and watchlist retention

Code: `backend/src/historical_data/retention.rs`, worker loop in `backend/src/bin/worker.rs`.

| Env | Default in prod compose | Effect |
|-----|-------------------------|--------|
| `HISTORICAL_WATCHLIST_RETENTION_ENABLED` | unset (`0`) | Retention ticks **disabled** |
| `HISTORICAL_WATCHLIST_RETENTION_APPLY` | unset | When enabled, dry-run unless `1` |

**Decision:** **Do not** mount the HDD on **worker** in `docker-compose.prod.yml`.

- Retention deletes Parquet under `CLOB_CAPTURE_DATA_DIR` and needs a **writable**, guarded path — same contract as capture, not catalog API.
- Worker only attempts retention when `HISTORICAL_WATCHLIST_RETENTION_ENABLED=1` **and** `CLOB_CAPTURE_DATA_DIR` resolves via `resolve_capture_dir`.
- Without a worker mount, each tick logs **`historical watchlist retention: bad capture dir`** and skips — **worker stays healthy**.

**Operational consequence:** Watchlist retention on production requires either (a) enabling retention on a host/process that runs worker **with** capture-grade writable HDD config (future explicit compose profile, not Coolify default), or (b) leaving retention off and using admin purge tools via API (purge needs RW; **not** available through read-only API mount — use capture host or operational procedure).

For typical Coolify deploy: **retention off**, catalog read via API, capture on separate compose.

## Validation (read-only)

```bash
COMPOSE_FILE=docker-compose.prod.yml bash scripts/deploy/validate-clob-compose.sh
bash scripts/deploy/test-validate-clob-gate.sh
COMPOSE_FILE=docker-compose.prod.yml bash scripts/deploy/validate.sh   # includes clob check
```

Checks: API env, read-only binds, `create_host_path: false`, no capture service in prod compose, worker without HDD mounts.

## Recovery procedure

1. On host: `bash scripts/clob-capture-hdd-check.sh` → `capture hdd ok`.
2. Ensure fstab mount and marker file (see `docs/PRODUCTION_DEPLOYMENT.md` §5).
3. Redeploy Coolify stack (`docker-compose.prod.yml` only).
4. Start capture when ready: `bash scripts/clob-capture-up.sh`.
5. If API historical routes fail: inspect API logs for mount guard errors; verify bind sources exist and UUID matches.

## Related

- `docs/PRODUCTION_DEPLOYMENT.md` — full production guide
- `docs/deployment/COOLIFY.md` — Coolify UI
- `.cursor/skills/historical-data-recording/SKILL.md` — recording integrity rules