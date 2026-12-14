# Historical Replay worker (isolated)

Historical Replay is strategy-agnostic historical infrastructure: it replays the independent Capture V2 archive without a live market connection. The current worker executes GDSM replay batches (`gdsm::step`), one consumer of the archive; Capture V2's recorded market list is never controlled by GDSM. Canonical architecture: `AGENTS.md` → **“Capture V2 — purpose and architectural philosophy (canonical)”**.

Heavy Parquet replay and `gdsm::step` batches run in **`pom-historical-replay-worker`**, not in `pom-api` or `pom-worker`.

## Flow

```text
User UI → pom-api (CRUD + preflight + idempotent launch)
       → PostgreSQL gdsm_replay_runs (draft/ready/running/paused/…)
       → pom-historical-replay-worker
            claim (lease + fence)
            → catalog-first metrics (or opt-in full scan)
            → dataset preparation (fan-in, cancellable, lease-protected)
            → run_gdsm_streaming (bounded 120-step batches over one shared wallet)
            → journal + decisions + report
```

The worker holds the lease with a dedicated heartbeat thread, so a long Parquet
merge or step batch cannot make a healthy run look stalled or let another worker
steal it.

## API boundaries

- **`POST …/launch`**: atomic idempotent create-or-reuse + `ready` (`config_fingerprint` + partial unique index). Returns `{ id, status, existing, created, queued, message, fingerprint }`.
- **`POST …/`**: creates a `draft` (or reuses the active run with the same fingerprint); `created`/`existing` say which.
- **`PATCH …/{id}`**: rejected while the run is `running`; re-derives `config_fingerprint` when the config changes.
- **`POST …/ready`**: catalog `preflight` + `fingerprint_from_catalog` (tape identity; no full Parquet load).
- **`GET …/datasets?refresh=true`**: schedules background `refresh_catalog`; returns current index immediately (`refresh_scheduled: true`).
- **`GET …/{id}/status`**: row status + progress + run health (`health`, `stalled`, `worker_active`, heartbeat/progress ages).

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

## Progress (`gdsm_replay_runs.progress`)

| Stage | When it is written | What it means |
|-------|--------------------|----------------|
| `queued` | run row inserted (`draft`/`ready`) | waiting for a worker; not stalled |
| `claiming` | worker claimed the run | lease acquired, validation starting |
| `catalog_validation` | catalog-first metrics resolved | event/gap **estimates** from `catalog/index.json` |
| `tape_metrics_scan` | only when `GDSM_REPLAY_FULL_TAPE_SCAN=1` or the catalog index is missing | real Parquet scan with incremental `events_processed`/`chunks_processed` |
| `dataset_preparation` | parquet opens + fan-in rewrite | `chunks_total`/`chunks_processed` (files), `fan_in_prep.*`, heartbeat-driven updates |
| `engine_initialization` | merged stream opened | step/event totals known (or still estimated) |
| `gdsm_execution` | each step batch | `events_processed`, `completed_steps`, decisions/orders/fills/merges, `capital_available`, `current_market_ts` |
| `finalization` | last batch of a completed run | report/analytics being written |
| `completed` / `failed` / `paused` / `stopped` | terminal or user-controlled | see cancellation below |

Progress field semantics:

- `events_total` + `events_total_is_estimate`: catalog-derived totals are **estimates**. They are used for scale and rate, never as a precise percentage; `progress_percent` is `null` while the only denominator is an estimate.
- `total_steps` / `completed_steps`: replay seconds. Once a batch reaches the end of the tape these are measured counters and replace the estimates (`events_total_is_estimate` becomes `false`).
- `events_processed`: events actually consumed from the merged stream (cursor-aware), not a proportional guess.
- `last_progress_at`: time of the last progress checkpoint. `locked_at`: time of the last lease heartbeat (see below). They are independent.
- `estimated_remaining_seconds`: only emitted from a measured rate with remaining work; otherwise `null` (the UI shows `—`).
- `fan_in_prep`: `segments_total`, `segments_merged`, `intermediate_runs_created`, `elapsed_seconds`, `disk_used_bytes` for the hierarchical merge.

## Heartbeat, lease and stalled detection

- `gdsm_replay_runs.locked_at` is the lease. The worker renews it every ~2s from a **dedicated OS thread** (`RunLease`) that is independent of the async task and of blocking Parquet work.
- `progress.last_progress_at` moves only on real checkpoints, so a quiet counter is normal during a long merge or a 120-step batch.
- `GET …/{id}/status` returns `health` (`queued`, `active`, `slow_but_healthy`, `stalled`, `worker_lost`, `stopped`, `paused`, `failed`, `completed`), plus `stalled`, `worker_active`, `heartbeat_age_seconds`, `progress_age_seconds`, `stale_after_seconds`.
- A run is **stalled** only when the lease itself is older than `GDSM_REPLAY_LOCK_STALE_SECS` (default 120). A healthy worker is never marked stalled because one counter did not change.
- `store::claim_run` uses `FOR UPDATE SKIP LOCKED` and only takes `ready` rows or `running` rows whose lease is stale, so a live worker cannot lose its run. Every worker write is fenced on `worker_id`; a worker that lost its lease gets `checkpoint rejected: run is owned by another worker` instead of corrupting the run.


## Idempotency

`config_fingerprint` (SHA-256 of the canonical replay config) plus partial unique index `gdsm_replay_runs_active_config_fingerprint` on `(user_id, config_fingerprint)` for `draft|ready|running|paused` prevents duplicate active jobs.

- Canonical identity covers capital, fee/slippage/latency, sim/quote mode, `gdsm_config`, the selected market set (order-insensitive, deduplicated), sources, `from_ms`/`to_ms`, playback speed/factor, integrity mode and `batch_steps`. Market titles and market order do not change the fingerprint; a missing `condition_id` is rejected instead of silently ignored.
- `POST …/launch` is one transaction: per-user advisory lock → reuse-or-insert → queue as `ready`. Concurrent identical requests therefore converge on one row and both receive `existing: true` with the same `id`.
- The unique index is the database backstop. If a writer outside the advisory lock wins the race, the `23505` violation is reconciled by re-reading the winning row instead of failing the caller.
- Different users never interfere (the key is `(user_id, fingerprint)`); different capital, windows or market sets are separate runs.
- `completed` / `failed` / `stopped` runs never block a new submission.
- A `paused` duplicate returns the paused run (`existing: true`, `queued: false`); it is **not** auto-resumed — resume is an explicit action.
- Editing a draft/config moves `config_fingerprint` with it, so a later launch of the edited config reuses that run instead of inserting a twin.

## Migration `0068_gdsm_replay_config_idempotency`

- Adds `gdsm_replay_runs.config_fingerprint` (nullable) and the partial unique index + a lookup index.
- Safe for existing data: pre-0068 rows have `NULL` fingerprint and are excluded by the index predicate. **Nothing is deleted, merged or rewritten**, and pre-0068 active runs simply are not deduplicated (they keep their own claim lease).
- A guard block aborts the migration with an actionable `RAISE EXCEPTION` (user, fingerprint, duplicate count, remediation `UPDATE`) if duplicates already exist, instead of creating an index over inconsistent data.
- API and worker images must ship together: an older API does not write `config_fingerprint` (so idempotency is weaker until it is replaced), and the new worker/API `SELECT` expects the column to exist.

## Catalog-first metrics and the optional full scan

Default execution does **not** pre-scan the tape:

1. `catalog_tape_metrics` reads `catalog/index.json` (events, gaps, min/max, sealed segments).
2. The merged stream then reads the Parquet tape exactly once for the batch.
3. `historical_backtest::tape_scan_probe()` counts real full scans; `gdsm_replay_catalog_first` asserts it stays `0` on the default path and `1` when `GDSM_REPLAY_FULL_TAPE_SCAN=1`.

`GDSM_REPLAY_FULL_TAPE_SCAN=1` (or a missing catalog index) opts into the real scan: it runs in `spawn_blocking`, streams `events_processed`/`chunks_processed` through a channel, renews the lease every ~2s, and polls an `AtomicBool` cancel flag on every event so a stop request is observed before the scan finishes. `spawn_blocking` alone cannot cancel a running closure — the flag is what makes cancellation effective.


## Cancellation, pause and partial journals

- `POST …/{id}/stop` and `…/pause` set the status in the API and clear `worker_id`; the worker's lease thread sees the new status on its next beat (~2s) and sets the cancel flag.
- The flag is polled by the tape-scan loop (per event), the fan-in merge loop (per group and every 2048 events), and between phases, so a stopped run never proceeds into `engine_initialization` or GDSM execution.
- GDSM execution itself runs one bounded batch (default 120 steps), so a stop during execution is honoured at the end of that batch.
- Journal rows, decisions and the final progress snapshot are still persisted for a stopped/paused run (writes are fenced, but a user-controlled status keeps the journal). Stopping one run never touches another run's row.
- A worker whose lease was taken over writes nothing: checkpointing returns `run is owned by another worker`.

## Troubleshooting

| Symptom | Meaning / action |
|---------|------------------|
| Launch returns `existing: true` repeatedly | Idempotency is doing its job — stop/finish the active run, or change capital/window/markets |
| `another active replay already uses this configuration` | A config edit collided with the unique index; stop the other run first |
| `health: slow_but_healthy` | Lease is renewing, counters are quiet (long merge/batch). Not a failure |
| `health: stalled` / `worker_lost` | Lease expired. Check `historical-replay-worker` logs/health; the run is reclaimable by the next worker |
| `replay catalog estimate N events exceeds limit` | `GDSM_REPLAY_MAX_EVENTS_PER_JOB` too low for the selected window |
| `strict replay blocked: N gap row(s)` | Replay integrity mode `strict` with gaps in the window; use `gap_aware` or narrow the window |
| Migration 0068 fails with the duplicate guard | Follow the printed `HINT` `UPDATE`, keep one active run, re-run the migration |
| `dataset preparation cancelled` | Stop/pause landed during preparation — expected, journal preserved |

## Checkpoints, resume and report fidelity

A batch checkpoint is the tuple persisted in `gdsm_replay_runs.resume`:

| Part | Meaning |
|------|---------|
| `state` | Full `EngineState` (capital, orders, fills, merges, per-market inventory, stats) — cumulative counters come from here, never from a per-batch tally. |
| `next_step` | Absolute number of replay seconds already applied. |
| `journal`, `equity_curve`, `drawdown_curve`, `daily_pnl`, `rejected_notes` | Report series carried so the finished report matches a continuous run. |
| `gaps`, `integrity` | Gap/integrity counters carried for the same reason. |
| `replay_snapshot` | Restored books/history/mid windows/segment refs for the resume point. |
| `tape_cursor` | Per-segment `next_row_index` + `last_key` + `events_consumed`, anchored on the **last applied** event. |

Rules that keep a resumed run identical to a continuous one:

- **Absolute step indexing.** When the merged stream is already positioned at the cursor, the engine starts its step counter at `next_step`; otherwise it starts at 0 and skips the already-applied steps itself. (Starting at 0 for a cursor-positioned stream skipped real steps and reused audit `step_index` values.)
- **Look-ahead rewind.** The step grouper peeks the first event of the next second to find the group boundary. That event is pulled from the merge but never applied, so `MergedReplayEvents::checkpoint_cursor` rewinds its leaf and anchors `last_key` at the last applied event. Persisting the raw merge position loses the first event of every batch boundary.
- **Fan-in cursors advance.** For >`max_merge_fan_in` segments the merged stream is a rewritten JSONL; leaf positions are advanced from each event's `segment_sha`/`row_index`, so a fan-in resume does not replay the tape from the same point.
- **Mismatched cursor ⇒ full replay.** If the saved cursor's tape fingerprint no longer matches, the worker clears `resume.tape_cursor`; the engine then rebuilds books from the tape and skips applied steps (no stream-at-cursor assumption).
- `run_gdsm_streaming` must receive `total_seconds_hint = None` when the step total is unknown (catalog-first metrics), otherwise any resume is rejected as “past the tape”.

Regression coverage: `cargo test --test gdsm_historical_replay_recovery` (continuous vs. resume after one batch, after several batches, partial fills, open inventory, completed merges, full-report equality, boundary rewind).

## Performance validation (real archive, measured)

Environment: developer workstation (Ubuntu 24.04, 31.9 GiB RAM but shared with the dev Docker stack + IDE; **swap exhausted**, `systemd-oomd` active), release build of the measurement harness (`backend/tests/gdsm_replay_production_perf.rs`, `--release`).

Archive used (real CLOB capture from the dev capture volume, copied read-only to `/var/tmp` — no production data touched):

| Property | Value |
|----------|-------|
| Parquet segments / manifests | **25,321 / 25,321** |
| Archive size | **3.3 GiB** (average segment ≈ 130 KiB — many tiny segments) |
| Markets in archive | **14** real conditions (+1 synthetic `cond-hist` from the e2e fixture) |
| Subsets prepared for measurement | 6 markets / 11,839 segments / 1.6 GiB; 1 market / 2,026 segments / 306 MiB |

Measured findings:

- **`refresh_catalog` is O(events), not O(segments).** `catalog::inspect()` fully decodes every segment (`load_events`) to compute per-token contributions. On this host a 2,026-segment / 306 MiB subset had **not finished refreshing after 7 minutes** (>200 ms/segment, swap thrashing), and the full 25,321-segment archive did not finish within 10 minutes before being killed under memory pressure. Consequence (by design): the replay **worker never refreshes the catalog** — it reads `catalog/index.json` (`load_catalog`, milliseconds); refresh belongs to the API's background task (`GET …/datasets?refresh=true`) and should run where the archive is warm.
- **`tape_fingerprint` is O(archive bytes) per call.** It SHA-256s every selected segment; the worker computes it once per batch (`process_claim`). For the 1.6 GiB subset that is ~1.6 GiB hashed per batch. (Follow-up: derive the fingerprint from the catalog's sealed-segment SHAs instead of re-reading files.)
- **The default path never scans the tape.** Verified functionally by `gdsm_replay_catalog_first` (0 scans on the default path, exactly 1 with `GDSM_REPLAY_FULL_TAPE_SCAN=1`) and structurally by the stage sequence (`catalog_validation` → `dataset_preparation`).

**Not measured (explicitly):** dataset discovery, dataset preparation, first/subsequent batch duration, total run time, peak RSS, temp disk usage and cancellation latency for the **target 30-market / ~22,844-segment / ~1M-event** workload could **not** be measured here: the local archive has 14 markets (not 30), and this host cannot complete a catalog build over even a 2 k-segment subset while the dev Docker stack + IDE hold RAM with swap exhausted (`systemd-oomd` killed earlier attempts). These numbers must be captured on the target deployment with the production archive before any throughput claim. The harness is committed for exactly that purpose:


```text
POM_REPLAY_PERF_DIR=<archive> POM_REPLAY_PERF_MARKETS=30 \
  cargo test --release --test gdsm_replay_production_perf -- --ignored --nocapture
# optional: POM_REPLAY_PERF_FULL_SCAN=1 adds the opt-in full-tape scan measurement
#           POM_REPLAY_PERF_BATCH=120 POM_REPLAY_PERF_BUDGET_SECS=900
```

## Prepared dataset cache — design and decision (not implemented)

**Problem.** When the selected tape has more than `GDSM_REPLAY_MAX_MERGE_FAN_IN` (default 64) segments, each 120-step batch re-runs the hierarchical fan-in: it reopens every remaining Parquet segment and rewrites the merged stream to a temp JSONL. Cost is roughly O(remaining tape) per batch, i.e. quadratic in the number of batches for a large archive.

**Design (for a follow-up change).**

| Aspect | Design |
|--------|--------|
| Layout | `<cache_root>/<run_id>-<tape_fp[..12]>/` with `prepared.jsonl` (merged order), `steps.idx` (one line per step: `{"step":N,"offset":B,"ts":S}`), `manifest.json` (run id, worker id, tape fingerprint, filter hash, created/updated, bytes, segments, steps), `owner.lock` (worker id + heartbeat timestamp). |
| Storage | One workspace per active run (`GDSM_REPLAY_MAX_CONCURRENT_JOBS` ≤ 2) plus TTL'd orphans; hard-bounded by `GDSM_REPLAY_MAX_MERGE_TEMP_DISK_BYTES` and a new `GDSM_REPLAY_CACHE_TTL_SECS` (proposed 6 h). |
| Lifecycle | Prepare once on the first batch (before `engine_initialization`); later batches open `prepared.jsonl` and seek to `steps.idx[next_step]`, so the resumed batch starts exactly on a step boundary. Delete on `completed`, `failed` and `stopped`; keep on `paused` (bounded by the TTL). |
| Crash recovery | `manifest.json` is written atomically (temp + rename) as the last step of preparation; a workspace without a manifest is incomplete and is deleted. The `owner.lock` heartbeat is refreshed by the existing `RunLease` thread (2 s). |
| Cross-worker safety | A worker only reuses a workspace whose manifest matches its own `(run_id, tape_fingerprint, filter hash)`; it never deletes a workspace whose owner heartbeat is younger than the lease stale window, so one worker cannot remove another's active dataset. |
| Cursor | `TapeCursor` (or `Resume`) gains `prepared: Option<{workspace, offset, step}>`; the offset is authoritative on resume, and a tape/filter change invalidates the workspace instead of silently mixing datasets. |

**Decision: not implemented in this change.** Reasons:

1. It is a *performance* optimisation with **zero** correctness benefit — the current per-batch preparation is correct (verified by the resume-fidelity suite).
2. It requires a new checkpoint payload and invalidation rules in exactly the code path that was just repaired (P0). A subtle bug there silently corrupts replay results, which is worse than slow batches.
3. The archive measured here (§ Performance validation) has to be benchmarked with the cache before adoption; the expected win depends on batch count, which catalog-first metrics cannot even predict up front.
4. Adopting it needs new GC/locking code that must be validated for crash recovery on the production HDD volume.

Follow-up plan: implement behind `GDSM_REPLAY_PREPARED_CACHE=1` (default off), re-run `gdsm_historical_replay_recovery` and `gdsm_historical_replay` with the flag on, and only then consider flipping the default.


## Known limitations

- **Preparation is repeated per batch.** The fan-in merge rewrites the selected tape to a temp JSONL stream for each 120-step batch, so a run over a very large path set re-reads the tape per batch. It is cancellable, lease-protected and progress-reported, but it is not cached between batches (design and decision above). Reducing `GDSM_REPLAY_MAX_BATCH_STEPS`/`batch_steps` does not fix that; larger batches reduce the number of preparations.
- **Execution is one bounded blocking batch.** Stop/pause is observed between phases and at batch boundaries, not mid-step.

## Production validation procedure (after an authorized deploy)

1. `scripts/verify-migration-checksums.sh` and confirm migration `0068` applied (`_sqlx_migrations` version 68).
2. `GET /health` on API; `pom-historical-replay-worker --health-check`.
3. Submit one small replay (1–2 markets, short window) and confirm: one run row, `queued` → `claiming` → `catalog_validation` → `dataset_preparation` → `gdsm_execution` → `completed`, `events_total_is_estimate` flips to `false`, and `heartbeat_age_seconds` stays below the stale window during preparation.
4. Submit the same configuration twice (and double-click the UI button): exactly one active run, second response `existing: true`.
5. Stop a run during `dataset_preparation`: status becomes `stopped`, no new active run is created, journal rows for completed batches remain.
6. Confirm unrelated runs are untouched (separate rows, separate leases).

This procedure validates behavior, not performance: production-scale timing is not measured by it.


## Local dev

`docker-compose.dev.yml` service `historical-replay-worker` with `docker/dev-replay-worker-watch.sh`.