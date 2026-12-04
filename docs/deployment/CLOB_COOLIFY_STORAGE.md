# CLOB catalog storage — Coolify / production API + Worker

Single compose file: **`docker-compose.prod.yml`**. Coolify must **not** use a second compose overlay for catalog access.

Capture (writable WebSocket recorder) and Capture Supervisor stay on **`docker-compose.capture.yml`** and operator scripts — they are **not** started by Coolify.

## Architecture

| Component | Compose / start | HDD access |
|-----------|-----------------|------------|
| **api** | `docker-compose.prod.yml` | Bind `/mnt/pommarket-clob/market_capture` → `/data/market_capture` **read-only** |
| **worker** | same prod file | Same **read-only** bind as API (Historical Replay worker reads Parquet via `resolve_capture_dir`) |
| **admin / user** | same prod file | **No** capture bind — frontends proxy to API only |
| **clob-capture** | `docker-compose.capture.yml` + `scripts/clob-capture-up.sh` | **Read-write**, mount guard + write probe |
| **postgres** | prod file | Catalog metadata in DB; tape bytes on HDD |

### API and Worker environment (shared anchor in compose)

| Variable | Value | Role |
|----------|-------|------|
| `CLOB_CAPTURE_DATA_DIR` | `/data/market_capture` | Parquet root inside container (catalog index + segments) |
| `CLOB_CAPTURE_MOUNT_GUARD` | `1` | Fail-closed mount / marker / ext4 / UUID |
| `CLOB_CAPTURE_CATALOG_READ_ONLY` | `1` | Skip write probe; catalog consumers must not mutate segments |
| `CLOB_CAPTURE_DISK_UUID` | `2074496e-f50e-431a-a74d-1abe609ee656` (override via env) | Production Seagate disk |
| `CLOB_CAPTURE_HOST_DATA` | `/mnt/pommarket-clob/market_capture` (host override) | Bind source on VPS |

Both **api** and **worker** bind-mount:

- Host `${CLOB_CAPTURE_HOST_DATA}` → `/data/market_capture` with `read_only: true` and `create_host_path: false`
- `/dev/disk/by-uuid` (read-only) for `mount_guard.rs` device identity checks

Historical Replay (`tick_replay_runs` → `load_events`) uses the **same** `resolve_capture_dir` / catalog paths as Historical Data HTTP. Mounting only a subdirectory of Parquet without the catalog index root is insufficient — use the full `market_capture` tree.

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

Historical Data routes and the Historical Replay worker call `resolve_capture_dir` when reading Parquet; bad mount → clear errors, not unguarded SSD paths.

## Historical Replay dependency

GDSM Historical Replay queues runs via API (preflight/create/ready) but **executes** in the worker loop. Without the worker RO catalog mount, runs can sit in `ready`/`running` while tape load fails.

After deploy, verify worker can resolve capture dir (same guard as API) before expecting replay progress in the UI.

## Worker and watchlist retention

Code: `backend/src/historical_data/retention.rs`, worker loop in `backend/src/bin/worker.rs`.

| Env | Default in prod compose | Effect |
|-----|-------------------------|--------|
| `HISTORICAL_WATCHLIST_RETENTION_ENABLED` | unset (`0`) | Retention ticks **disabled** |
| `HISTORICAL_WATCHLIST_RETENTION_APPLY` | unset | When enabled, dry-run unless `1` |

**Retention vs replay:** The worker RO catalog mount supports **reading** tape for replay only. Watchlist retention **deletes** Parquet and still requires a **writable**, guarded capture path (capture compose / dedicated host job).

- With retention **off** (default), worker uses RO mount for replay; retention ticks log **`historical watchlist retention: bad capture dir`** and skip — worker stays healthy.
- Enabling retention on the Coolify worker without a RW capture mount does **not** delete data; configure retention only on a process with capture-grade **write** access.

For typical Coolify deploy: **retention off**, catalog read via API + worker RO binds, capture on separate compose.

## Validation (read-only)

```bash
COMPOSE_FILE=docker-compose.prod.yml bash scripts/deploy/validate-clob-compose.sh
bash scripts/deploy/test-validate-clob-gate.sh
COMPOSE_FILE=docker-compose.prod.yml bash scripts/deploy/validate.sh   # includes clob check
```

Checks: API and worker env parity, read-only binds on both, `create_host_path: false`, no capture service in prod compose, admin/user/migrate without HDD mounts.

## Recovery procedure

1. On host: `bash scripts/clob-capture-hdd-check.sh` → `capture hdd ok`.
2. Ensure fstab mount and marker file (see `docs/PRODUCTION_DEPLOYMENT.md` §5).
3. Redeploy Coolify stack (`docker-compose.prod.yml` only).
4. Start capture when ready: `bash scripts/clob-capture-up.sh`.
5. If API or replay worker historical paths fail: inspect logs for mount guard errors; verify bind sources exist and UUID matches.

## Related

- `docs/PRODUCTION_DEPLOYMENT.md` — full production guide
- `docs/deployment/COOLIFY.md` — Coolify UI
- `.cursor/skills/historical-data-recording/SKILL.md` — recording integrity rules