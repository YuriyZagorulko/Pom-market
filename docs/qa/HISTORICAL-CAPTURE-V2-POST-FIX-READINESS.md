# Historical Capture V2 — post-fix readiness

Date: 2026-12-08. Local only. Nothing was committed, pushed, deployed, or applied to a database.

Decision: **NOT READY — BLOCKERS REMAIN**

This is not a production-readiness decision. V2 stays unwired. Migration `0071` stays unapplied.

## Repository state

- Branch: `feature/gdsm-passive-accumulation`
- HEAD: `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8` (unchanged)
- `main` and `origin/main`: `82aa90009dd84bffacbbab9666d894504a6752bb`

This task edited:

- `prototype/capture-v2/src/store.rs` — sequence resume was already present; this task added the directory lock, fail-closed seal checks, and tests
- `prototype/capture-v2/src/catalog.rs` — `reconcile` fails when a seal names a missing Parquet file
- `backend/src/historical_backtest/execute.rs` — `V2Only` preflight now refuses instead of skipping the L2 check
- `backend/src/historical_backtest/v2_source.rs` — boundary test for that refusal
- this report

`prototype/` remains untracked. `v2_source.rs` and `0071_capture_v2_catalog.sql` remain untracked. No commit.

At the start of this task the GDSM/worker diff hash was `a657641c3b8d04f5e6f3e0e8f47e4dd30de2c96ac5bb165044a4c973fa36e2a0`. At the end it was `48a0fee04097da20f5ee35128d24fd7dc333ec3ff190fa071eb8e71fff219462`. The tree also gained `backend/src/gdsm/residual.rs` and a modification of `apps/user/src/app/gdsm/[id]/page.tsx`. This task did not edit those files and did not revert them. `backend/src/bin/worker.rs` was not edited.

## Sequence fix

Verified against current code and re-run. `Store::recover` sets the next sequence to one past the higher of the seal watermark and the durable WAL high. A numeric `wal.ckpt` above both refuses open.

The regression `compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark` still passes: first sequence `0`, seal watermark `0`, empty WAL, next sequence `1`, `durable=true`, drop without shutdown, second open recovers that event. `an_abrupt_exit_after_a_durable_ack_is_recovered_with_the_later_sequence` still passes with `process::exit(0)`.

On the one-hour directory, after shutdown:

| Observation | Measured value |
|---|---|
| Seal watermark (`wal_seq_end`) | `1353574` |
| Next `ingest_seq` | `1353575` |
| `durable` | `true` |
| Events recovered on the following open | `1` (`postfix-restart`) |
| Seals before / after that restart | `2753` / `2754` |
| Catalog lines after | `2754` |
| WAL length after the final shutdown | `0` |
| First open of the sealed tree | `7311` ms |
| Open that recovered the new event | `7516` ms |

A second `Store::open` while that owner was alive failed with `owned by another process`.

## Single-writer lock

`Store::open` takes `flock(LOCK_EX | LOCK_NB)` on `capture.lock` before it opens the WAL. The fd is held in `DirLock` until the store is dropped, and `Drop` joins the sealer before the fd is closed. The lock file is not unlinked. A leftover file is not an owner: the kernel releases the lock when the process exits, including after `SIGKILL`.

Verified on this Linux host:

- A stale `capture.lock` does not block the first open.
- A second open of the same directory fails with `owned by another process` and does not open the WAL.
- Dropping the owner lets a later open succeed. The lock file is still present.
- A child killed with `kill -9` releases the directory; the parent then opens it.
- Eight processes racing one directory produced one winner and seven losers.

The mechanism is Unix `flock`. That is the deployment OS. It was not tested on Windows. Two threads that share one `Store` are still one owner; the lock is per process open, not a mutex around `push`.

## Runtime and catalog boundaries

Verified by search of `backend/**/*.rs`:

- `load_v2` is defined in `backend/src/historical_backtest/v2_source.rs` and called only from that file’s tests.
- `execute::preflight` does not call `load_v2`.
- No backend file other than `v2_source.rs` calls `capture_v2::` or `Store::open`.
- `0071` table names are not referenced by the writer or the reader. The migration was not applied. The file catalog is `catalog.jsonl`.

`classify`: empty sources and paths containing `l2_capture` are `V1Only`. `V2_ONLY` or a path containing `capture_v2` is `V2Only`. Mixing the two is an error. Nothing in this tree turns V2 on by default.

Before this task, `V2Only` skipped the L2 sentence and then still evaluated the V1 `catalog.markets` map. That arm now adds: `V2 replay is not connected. This path will not skip the CLOB L2 check or read a V2 catalog.` Preflight stays not ready. It still does not read `catalog.jsonl`. The caller’s V1 `Catalog` value is still walked for market presence; that walk is not a V2 replay. `l2_capture` does not receive the V2 refusal. Test: `v2_only_preflight_refuses_instead_of_skipping_the_l2_check`.

What is still missing, and was not built because this task forbids connecting V2 to the live path:

- `execute` never calls `load_v2` and never iterates V2 events.
- Historical replay, the worker, and `pom-clob-capture` still use V1.
- There is no writer into `capture_v2_sessions` / `capture_v2_files`.

The uncommitted path dependency in `backend/Cargo.toml` and the Dockerfile `COPY` of `prototype/capture-v2` remain. They make a backend image build require the prototype. They do not start a V2 writer.

## V1 / V2 isolation

V1 paths are unchanged by the lock and the seal check. A V2 reader that is pointed at `l2_capture` or `dataset=l2` returns `refusing to read a V1 l2_capture path`. A missing V2 catalog returns `will not fall back to V1`. An unpublished Parquet file is not returned by `load_v2`. Those checks are in `v2_source` tests, which passed.

The hour probe wrote only `/tmp/capture-v2-hour-postfix`. It does not open Postgres, the worker, or GDSM.

## Seal and catalog scalability

`Config::production` seals on 2,048 rows, 8 MiB, or 5 seconds, on 4 shards. The hour’s 2,753 files in 3,600 seconds is about 0.76 files per second, which matches one age seal per shard per 5 seconds. That is a measured growth rate for this probe, not a production forecast. The same rate continued for an hour would be on the order of 66,000 files per day. That daily figure is an extrapolation.

`load_seals` still hashes every sealed Parquet on every open. Hashing is what detects a same-path rewrite. Skipping it would miss content changes that keep the recorded length. This task did not add a trust manifest.

Open of the hour tree (2,753 seals, 103 MB) took 7,311 ms. The following open, which also hashed those files and recovered one WAL row, took 7,516 ms.

Catalog append writes one JSON line and `sync_all`s the file. The directory is fsynced when the file is created. `load` skips a torn last line and collapses duplicate shas. `reconcile` appends any valid seal the log does not yet name. Existing crash-point tests still pass, including `every_crash_point_reopens_without_losing_the_event`. That is crash repair, not a single atomic catalog snapshot.

A seal whose Parquet is missing, or whose bytes do not match `sha256` / `bytes`, now fails `Store::open` (`sealed parquet is missing` or `seal mismatch`). `reconcile` also fails on a missing Parquet. Restoring the original bytes lets open succeed. An incomplete `.tmp` is still discarded. A torn `.seal.json` fails open at parse time. This detects the damage. It does not reconstruct an event whose WAL row was already compacted.

Seals were not merged. Doing that would be a new storage layout.

## Tests

Sequence, lock, and corrupt-seal filter, before the hour:

```
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib -- --test-threads=8 \
  a_second_open a_killed_owner a_seal_whose_parquet compaction_then_reopen an_abrupt_exit \
  the_first_event several_events_before repeated_restarts a_wal_row_newer a_checkpoint_ahead
```

`ok. 10 passed` (the abrupt-exit child is inside that run).

Full crate test, before `reopen_an_external_capture_when_requested` existed:

```
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml -- --test-threads=8
```

- lib: `71 passed`
- `backfill`, `bench`, `collect`, `ingestprobe`, `rssprobe` unit tests: `0` tests each
- `forced_stop`: `2 passed` (`process_exit_with_a_pending_dedup_batch_recovers_from_the_wal_once`, `kill_minus_nine_keeps_only_events_acked_by_sync_durable`)
- doc tests: `0`

After the external-reopen test was added:

```
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop -- --test-threads=8
```

- lib: `72 passed; 0 failed`
- `forced_stop`: `2 passed; 0 failed`

`reopen_an_external_capture_when_requested` returns immediately unless `CAPTURE_V2_REOPEN_ROOT` is set. With that variable pointed at the hour directory it passed in 15.72 s and wrote `reopen-evidence.txt`.

Backend, only the V2 boundary module. Other backend tests were not run:

```
CARGO_TARGET_DIR=/tmp/pom-backend-v2-target cargo test --offline --manifest-path backend/Cargo.toml --lib historical_backtest::v2_source -- --test-threads=4
```

`ok. 3 passed; 0 failed; 724 filtered out`

The 724 figure is the count of backend lib tests that were not executed.

## One-hour run

Command, debug binary of the corrected crate, one process, isolated directory:

```
prototype/capture-v2/target/debug/ingestprobe hour /tmp/capture-v2-hour-postfix 3600 16
```

- Started `2026-12-07T22:23:37Z`, finished `2026-12-07T23:23:38Z`
- Active duration `elapsed_ms=3601113`. No pause was subtracted. The process did not restart.
- Exit code `0`
- Generated `1,367,247`. Intentional duplicate ids `13,672`. Accepted `1,353,575`. Accepted plus duplicates equals generated.
- Sealed rows at shutdown `1,353,575` (equal to accepted). Sealed files `2,753`. Catalog lines `2,753`.
- Backpressure `0`
- WAL after shutdown `0` bytes. Peak WAL during the hour `1,314,115` bytes.
- Unsealed peak `260,286` bytes. Oldest unsealed peak `4,999` ms.
- RSS `88,252` KiB at t=60 s, then `95,104` KiB at t=600 s, t=1800 s, and t=3600 s. Sample maximum `95,104` KiB. Shutdown print `vm_hwm_kib=94396`.
- p99 `8192` µs at t=60 s. p99 at t=600, t=1800, and t=3600 was `16384` µs. Maximum across 60 samples `16384` µs.
- Directory size after shutdown `103 MB`. Filesystem free space after the run was still about `16 GB`.
- The probe does not talk to GDSM or the worker. Confirmed by the process being a standalone binary on `/tmp/capture-v2-hour-postfix`.

The hour itself is one process. Sequence continuity across a restart was measured afterwards on that directory, in the table above. The post-hour check is not part of the 3,601,113 ms.

## Unresolved blockers

| Id | Severity | Where | Status |
|---|---|---|---|
| H1 | High | `v2_source::load_v2`; `execute::preflight` still walks the V1 catalog and does not load V2 events | Open. The L2 skip is closed. Replay is not connected, by the scope of this task. |
| H3 | High | `Config::production` (`seal_max_age_ms = 5000`), `load_seals` hash loop | Open. 2,753 files and a 7.3 s full hash were measured. Files were not repacked. |
| M1 | Medium | `dedup.rs` `DURABLE_SLOTS = 1 << 21` | Open. The hour stored about 1.35 million accepted ids. The next million grows the table. RSS was flat during this hour. |
| M2 | Medium | `catalog.jsonl` versus `backend/migrations/0071_capture_v2_catalog.sql` | Open. SQL catalog is unused and unapplied. |
| M3 | Medium | `load_seals` | Narrowed. Missing or corrupt Parquet now fails open. A compacted WAL row is still not rebuilt from a bad file. |
| L1 | Low | `dedup.rs` `id_key` | Open. 128-bit FNV. A collision would surface as `Duplicate`. |
| RPO | By contract | `Wal::append`, `wal_sync_every = 16` in production config | Unsynced tail is still outside `durable=true`. Forced-stop kill `-9` still keeps only fsynced events. |

## Readiness

**NOT READY — BLOCKERS REMAIN**

Sequence assignment and single-writer ownership are demonstrated, including on the hour-long directory. V2 is not a backtest source, seal-file growth is still linear with wall time, and open still hashes the whole history. Those are the reasons this is not ready for the next integration step. Do not integrate, migrate, deploy, commit, or push on the basis of this report.
