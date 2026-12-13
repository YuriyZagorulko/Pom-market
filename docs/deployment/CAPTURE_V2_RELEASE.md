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
| Retention under the budget | Retention runs on the recorder's maintenance thread every cycle, whether the socket is connected or not. It retires the oldest parts by ingest sequence: the catalog stops naming them first, and their seal and parquet are deleted an hour later (`retired.jsonl`). `status.json` → `compaction.retention_used_bytes`, `retention_retired_parts`, `retention_blocked_by_replay`, `retention_errors`. Before 2026-12-13 retention deleted only parquet files, which made the store fail to open once the budget was first reached. | `compact::background_tests::retention_*` |
| Dedup index growth | Bounded since 2026-12-13: daily generations, the last 7 days in memory (about 65 B a hot id: ~450 MB at 1 M events a day), older days frozen on disk (16 B an id, ~2 B an id of memory for bloom and fence). A frozen day is deleted only after retention has removed every part holding its sequences (`retention.kept_from`). The first open after the upgrade moves `committed.ids` and `dedup/log` into the newest generation and deletes them. Watch `dedup.hot_ids`, `dedup.frozen_gens`, `dedup.rebuilt_gens` and `dedup.last_freeze_ms` in `status.json`. | `reports/validation/CAPTURE-V2-FINAL-VALIDATION.md` |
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

### Background compaction

The recorder compacts its own store on a background thread. Nothing has to be scheduled on the host.

- **What it does.** Every closed 15-minute window of a shard becomes one part. Each closed UTC day is merged again, in batches of at most 25,000 rows.
- **Load.** A batch peaks at about 126 MiB. The thread runs at nice 10.
- **How sources go.** Replaced parts stay on disk for one hour. They are listed in `retired.jsonl`, so a replay that is already reading still finds them, and are deleted afterwards.
- **Expected store shape.** About 384 window parts a day while the day is open, and about 40 day parts after it closes, instead of ~50,000 five-second parts. Production volume is ~1 M rows a day.
- **Where to watch.** `status.json` → `compaction`. It shows `enabled`, `cycles`, `batches`, `errors`, `last_error`, `eligible_files`, `retired_pending`, `last_cycle_ms`, `config_warnings` and the `retention_*` counters.
- **Switches.** All are read when capture starts. None is needed: with no variable set, compaction is on with the defaults below. `CAPTURE_V2_COMPACT` accepts `off`/`0`/`false`/`no`/`disabled` and `on`/`1`/`true`/`yes`/`enabled` in any case. A value that cannot be read (for example `of`, or a window under 60) keeps the default, recording continues, and the variable is listed in `status.json` → `compaction.config_warnings`. The variables reach the container through `env_file: .env` in `docker-compose.capture.yml`:

  | Variable | Default | Meaning |
  |---|---|---|
  | `CAPTURE_V2_COMPACT` | on | `off` disables background compaction |
  | `CAPTURE_V2_COMPACT_WINDOW_SECS` | `900` | Window length, at least 60 |
  | `CAPTURE_V2_COMPACT_INTERVAL_SECS` | `60` | Pause between cycles |
  | `CAPTURE_V2_COMPACT_MAX_ROWS` | `25000` | Rows per batch, 1,000–1,000,000 |
  | `CAPTURE_V2_COMPACT_TARGET_MIB` | `64` | Source bytes per batch, and the size at which a part is left alone |

- **First start on an existing store.** The backlog is merged in the first cycles. Measured on a copy of 3 production hours: 6,846 parts became 52 in 14 s, then 6 after the day merge. The parts read on open dropped from 144 MB to 40 MB. Store open went from 1.8 s to 0.3 s, and a full read from 7 s to 2 s.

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

It reads only `CAPTURE_V2_MAX_BYTES`, `POM_CAPTURE_IMAGE` (the capture pin) and `POM_BACKEND_IMAGE` from the env file. It never starts, stops or writes anything. Any `FAIL` line means: do not activate.

### To activate

1. Confirm the four prerequisites and a clean preflight.
2. Recreate capture through the existing pipeline. Dispatch `production-deploy.yml` for the published release with `recreate_capture=true` (see [RELEASE_AND_DEPLOY.md](RELEASE_AND_DEPLOY.md)). That run waits for the `production-capture` approval and moves the capture pin (`POM_CAPTURE_IMAGE`) to the release. An automatic deploy never does either. The host cutover env file cannot turn capture recreation on. That run also recreates migrate, api and worker on the same image, so the production paper worker restarts once. It resumes from PostgreSQL through the worker lease and startup reconciliation. A supervised start alone does not move capture to a new release. It starts the pinned image.
3. Check the supervisor `/status` (Bearer token): `capture.recorder.state` must be `running` and `backend_image.digest_mismatch` false (`matched_by` is `config_digest` or `manifest_digest`). Then check `<capture dir>/v2/status.json`. Its `phase` must be `running` (not `failed`, `disk_full` or `ingest_error`), `updated_ms` must advance about every 5 s, and `last_durable_seq` must keep rising over several minutes. On a clean stop the file goes `stopping` → `stopped` and records `stop_requested_ms`, `stopped_ms` and `shutdown_flush_ms`.
4. Run the preflight again. The image line must now read "runs the release image".

To stop recording, use Historical Data "Stop recording" (`supervisor_desired=stopped`). Never delete the V2 store to stop it.

## Rollback

0072 is additive and the previous image ignores it. Rolling back the backend image does not touch the V2 store. Rollback must not reintroduce a V1 recorder: V1 data is gone, and the previous image's V1 recorder would start a new V1 tree. If an older image ever has to run capture, keep capture stopped (`supervisor_desired=stopped`) until a V2-only image is back.
