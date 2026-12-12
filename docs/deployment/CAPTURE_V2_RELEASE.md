# Capture V2: the only capture architecture

V1 capture is permanently retired, and its data has been deleted. Capture V2 is the only recorder and the only replay source. There is no V1 fallback and no V1 compatibility layer.

## What the code enforces

| Area | Behaviour | Where it is enforced |
|---|---|---|
| Recorder | `pom-clob-capture` runs Capture V2 only. It writes under `<capture dir>/v2` after the HDD mount guard passes. There is no `CAPTURE_RECORDER` switch. | `backend/src/bin/clob_capture.rs` |
| Retired V1 subcommands | `probe`, `rtds`, `data-api`, `polygon`, `retain` and `rollup` exit with an error. They never touch a V1 tree. | `RETIRED_V1_COMMANDS` in `clob_capture.rs`; guard test `backend/tests/capture_v2_isolation.rs` |
| Capture compose | `clob-capture` is the only service. The V1 archive collectors (`rtds-archive`, `data-api-archive`, `polygon-archive`) are removed. | `docker-compose.capture.yml`; `mount_guard.rs` lib test; `scripts/ci/test-capture-isolation.sh` |
| Production storage budget | With the mount guard on, recording refuses to start without a positive `CAPTURE_V2_MAX_BYTES`. Without a budget, V2 retention never deletes a sealed part and the store would grow until the disk is full. | `clob_capture::capture_v2_storage_budget` (lib tests) |
| Replay source | An empty source list means the default V2 store, `<CLOB_CAPTURE_DATA_DIR>/v2`. `V2_ONLY:/path` selects another store. Any `l2_capture` source is refused (`V1_RETIRED`), and so is any unknown source. | `historical_backtest::v2_source::classify`; the worker has no V1 batch path |
| Replay on the read-only mount | The replay worker mounts the HDD read-only. The V2 retention guard (`replay.active`) cannot be written there, so replay runs without it and reports `retention_guard: false`. A part deleted mid-run fails the run; it is never skipped silently. | `historical_replay::worker::finish_v2_replay` |
| Replay lease | A V2 replay keeps its claim fresh with the run lease. A lost lease or a user stop prevents the result from being written. The replay itself runs on a blocking thread, off the async runtime. | `finish_v2_replay` (`RunLease`) |
| V1 archive operations | `POST /api/v1/historical-data/archive/purge` and `POST /api/v1/historical-data/integrity/check` return 400 with "retired V1 capture archive". The V1 catalog walk and the integrity walk skip `v2/`, so V1 code never reads, lists or deletes V2 files. | `api/historical_data_http.rs`, `historical_data/integrity.rs`, `historical_backtest/catalog.rs` |

## Migration 0071

`0071_capture_v2_catalog.sql` creates `capture_v2_*` tables. No code reads or writes them, because Capture V2 keeps its catalog on disk (`.seal.json`, `catalog.jsonl`).

The file sits outside the release chain, in `backend/migrations-capture-v2/`. No startup path applies it.

It is kept byte for byte because some development and test databases applied it before it left the chain. On those databases the startup ledger check still verifies its checksum (`db::release_migrator`, `UNUSED_CAPTURE_V2_CATALOG_MIGRATOR`). Editing or deleting the file would stop those databases from booting.

A production database at 0068 receives 0069, 0070 and 0072, all additive. It never receives 0071.

## Activating production recording (operator, after deploy)

A backend deploy does **not** recreate `clob-capture`: `RECREATE_CAPTURE` defaults to `0`, and the cutover fails if the capture container changed anyway.

The capture container keeps running its current image until its next supervised start. From then on it can only run Capture V2, and only when these prerequisites hold:

1. The HDD is mounted at `/mnt/pommarket-clob` with the expected UUID and the `.pommarket_hdd_mounted` marker (`scripts/clob-capture-hdd-check.sh`).
2. The capture user (`65534:65534`) can create `/mnt/pommarket-clob/market_capture/v2`.
3. The operator has set `CAPTURE_V2_MAX_BYTES` in the capture host `.env` to a budget that leaves free space on the HDD. Without it, capture refuses to start. That refusal is the intended fail-closed behaviour.
4. Capture is enabled in Historical Data settings, and the watchlist has markets.

### Before the backend deploy

Set `CAPTURE_V2_MAX_BYTES` in the capture host `.env` **before** the release that ships the V2 recorder is deployed. The deploy points `POM_BACKEND_IMAGE` at the new image, so the next time the supervisor starts capture for any reason (a crash, a reboot, a stop and start), it starts Capture V2. Without a budget, that start fails closed and recording stops.

Sizing: the budget is a byte count. Keep it at or below 80% of the HDD, and below what the HDD can hold next to its other data. Compaction needs free space of about three times the batch it rewrites, plus 64 MiB.

### Preflight (read-only)

On the capture host, from the deploy root:

```bash
bash scripts/deploy/capture-v2-preflight.sh .env
```

It runs the HDD check and verifies four things:

- the budget is positive and within 80% of the disk;
- the V2 store plus free space can hold the budget;
- the `v2` directory is owned or creatable by uid 65534;
- which image the running `clob-capture` uses.

It reads only `CAPTURE_V2_MAX_BYTES` and `POM_BACKEND_IMAGE` from the env file. It never starts, stops or writes anything. Any `FAIL` line means: do not activate.

### To activate

1. Confirm the four prerequisites and a clean preflight.
2. Recreate capture through the existing pipeline. Dispatch `production-deploy.yml` for the published release with `recreate_capture=true` (see [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md)). The host cutover env file cannot turn capture recreation on. That run also recreates migrate, api and worker on the same image, so the production paper worker restarts once. It resumes from PostgreSQL through the worker lease and startup reconciliation. Alternatively, let the capture supervisor start the container on its next supervised start.
3. Check the supervisor `/status`. Then check `<capture dir>/v2/status.json`. Its `phase` must not be `failed`, `disk_full` or `ingest_error`, and `last_durable_seq` must keep rising over several minutes.
4. Run the preflight again. The image line must now read "runs the release image".

To stop recording, use Historical Data "Stop recording" (`supervisor_desired=stopped`). Never delete the V2 store to stop it.

## Rollback

0072 is additive and the previous image ignores it. Rolling back the backend image does not touch the V2 store. Rollback must not reintroduce a V1 recorder: V1 data is gone, and the previous image's V1 recorder would start a new V1 tree. If an older image ever has to run capture, keep capture stopped (`supervisor_desired=stopped`) until a V2-only image is back.
