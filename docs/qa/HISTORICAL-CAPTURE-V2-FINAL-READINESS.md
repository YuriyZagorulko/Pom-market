# Historical Capture V2 — final readiness validation

Date: 2026-12-08. Local repository only. Nothing was committed, pushed, deployed, or applied to a database. Migration `0071_capture_v2_catalog.sql` is still untracked and was not applied. V2 was not made the default source. V1 data was not deleted. `CONFIRM_LIVE_TRADING` was not enabled.

Branch: `feature/gdsm-adaptive-unpaired`. HEAD: `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8`.

**Decision: do not migrate V2 to the default source.** The paired V1 `l2_capture` comparison has no dataset on this machine. The V2 checks that did run support event integrity, replay equality, and the concurrent cases listed below. Those results do not replace the missing V1 pair.

Machine-readable record: `docs/qa/historical-capture-v2-final-comparison.json`.

## Requirement results

| Requirement | Result |
|---|---|
| Paired V1 `l2_capture` vs V2 on the same markets and interval | **NOT TESTED** |
| V2 uncompacted vs compacted event identity, including book levels and `ingest_seq` | **PASS** |
| GDSM replay of the one-hour compacted tape vs the uncompacted copy, second invocation included | **PASS** |
| Orders, fills, and position changes reproduced under a tape that trades | **NOT TESTED** — this tape produced 0 orders and 0 fills on both sides |
| Reader before compaction, after publication, and while a killed compactor has published the catalog | **PASS** |
| Several readers across two compaction cycles | **PASS** |
| Compactor crash at the other three fault stages while readers are in another process | **NOT TESTED** |
| Open file descriptor held across unlink | **NOT TESTED** |
| Write latency with and without compaction, including the exact maximum | **PASS** as a measurement on this debug build |
| Seal hash, catalog validation, dedup ceiling, WAL sequence, crash points, compaction resume, same-length corruption | **PASS** |
| Default-source migration | **not recommended** |

## 1. Paired V1 / V2 capture

**NOT TESTED.**

Prerequisite that is missing:

- `/mnt/pommarket-clob` is not mounted.
- The V1 writer is `pom-clob-capture`. It requires `CLOB_CAPTURE_DATA_DIR`. With the mount guard on, `backend/src/clob_capture/mount_guard.rs` accepts only ext4 whose disk UUID is `2074496e-f50e-431a-a74d-1abe609ee656` and whose host marker is present.
- This machine's root filesystem is ext4 on `/dev/nvme0n1p5`. That is the disk the guard rejects.
- No local `l2_capture` tree was found to compare offline.

This pass did not start the production capture, did not create the production mount, and did not add a reader that treats a V1 tape as a V2 tape. There is no event-count, ordering, timestamp, identifier, price, sequence, duplicate, or interruption comparison between V1 and V2. The JSON record lists zero discrepancies because the comparison did not run, which is a missing measurement, not an empty diff.

## 2. Compacted vs uncompacted V2, then GDSM

The tapes are the existing one-hour synthetic capture and its compacted copy. They were not regenerated and the uncompacted tree was not compacted in place.

| | Uncompacted | Compacted |
|---|---|---|
| Path | `/tmp/capture-v2-hour-gdsm` | `/tmp/capture-v2-hour-gdsm-compact` |
| Directory size | 89 MB | 71 MB |
| Events loaded | 1,318,649 | 1,318,649 |
| Catalog entries read by GDSM | 1,399 | 2 |
| `ingest_seq` | 0 through 1,318,648, 1,318,649 unique | same sequence in the signature compare |
| Books / trades / price changes | 26,641 / 33,300 / 1,258,708 | same |
| Books missing bid or ask levels | 0 | 0 |
| Markets / tokens | `0xcond` / `yes`, `no` | same |
| Received-time span | `1700000000000098` … `1700003599979268` | same |

`compact::tests::compare_two_captures_when_requested` reloaded both trees this pass (138.95 s). Each event was compared, in order, on `event_id`, `ingest_seq`, `timestamp_received_us`, `event_type`, `condition_id`, `token_id`, `price`, `size`, `side`, `bids_json`, `asks_json`, and `raw_payload`. Mismatches: 0. First mismatch: none. `ingest_seq` on the uncompacted load is contiguous from 0. Because the signatures match, the compacted load has the same ids and the same sequence values.

Known storage differences, kept in the record and not treated as event mismatches:

- The catalog shrinks from 1,399 lines to 2 lines.
- The directory shrinks from 89 MB to 71 MB.
- The compaction report for that copy was `ok ms=218257 batches=46 sources=1443 outputs=46 rows=2933555`. `rows` sums output rows across passes, so it is larger than the 1,318,649 unique events.

The hour probe rewrote every 100th `event_id` onto the previous id. Those 13,319 duplicates were rejected before seal. They are absent from both trees. Compaction drops adjacent identical `event_id`s without comparing payloads. On this pair the unique count and the full signature, including `raw_payload` and both book sides, still match, so that rule removed nothing further.

GDSM used `run_gdsm_v2` → `execute::run_gdsm` → `gdsm::step`. Spec: capital 10000, `paper_10k`, `QuoteMode::Simultaneous`, `SimMode::Conservative`, slippage 0, latency 0, `ReplayIntegrityMode::GapAware`, `max_steps: None`, market `0xcond` / `yes` / `no`, `end_ts` 4_000_000_000.

This pass ran `hour_tapes_gdsm_when_requested` once (143.39 s). Result, same text as the earlier invocation on these directories:

`events 1318649/1318649 seals 1399/2 fingerprint_eq true fills 0/0 partial 0/0 orders 0/0 merges 0/0 paired 0/0 realized 0/0 unrealized 0/0 final 10000/10000 bankroll 10000/10000 same_report true`

`HistoricalReport` equality covers the fingerprint. Both bankrolls stay at 10000. A second process invocation produced that same record. Each invocation loads each tape once.

`paper_10k` submitted no orders on this spread, so fills, partials, merges, and position changes were not exercised. Agreement here is agreement on an idle run. The small fixture `compacted_and_uncompacted_v2_tapes_match_through_gdsm_step` also passed this pass; it is four book events, not the hour.

## 3. Concurrent readers and compaction

Isolated temp directories. The file catalog is what `read_range` opens. A missing `catalog.jsonl` returns an error that contains `will not fall back`.

| Case | Evidence | Result |
|---|---|---|
| Reader loads a catalog, then compaction retires those files before the reader opens them | `a_reader_discards_a_catalog_snapshot_retired_during_the_read` | **PASS** — the attempt is dropped and the next snapshot is read whole |
| Three readers looping across one compaction | `readers_during_compaction_each_see_one_complete_generation` | **PASS** |
| Readers already running, compactor killed after the catalog rename and before source deletion, then compaction resumed for two further batches, readers read again after publication | `readers_span_a_killed_compactor_and_two_cycles` (12 events, 3 readers) | **PASS** — every successful read had ids `e0`…`e11`, no reader error, reads after publication ≥ 3 |
| Missing catalog | same test | **PASS** — explicit error, no second source |
| Same-length and hash corruption | `a_same_length_rewrite_is_still_a_seal_mismatch` | **PASS** — open and read fail with `seal hash mismatch` |
| Compactor killed at `before_output`, `during_output`, `after_publish_before_catalog`, `after_catalog_before_retire`, then resumed, no concurrent reader | `an_interrupted_compaction_resumes_without_losing_events` | **PASS** |
| Those first three kill points while readers run in another process | — | **NOT TESTED** |
| A reader that keeps an open file descriptor or mapping while the compactor unlinks the source | — | **NOT TESTED** — the tested path re-opens by catalog path and retries when the path is gone |

`during_output` exits before `seal_rows`. It does not stop inside a parquet write.

Lib tests this pass: 86 passed. `ingestprobe` book-level test: 1 passed. `forced_stop`: 2 passed (`kill -9`, and process exit with a pending dedup batch).

## 4. Write latency

Hardware: Intel Core i5-10310U @ 1.70 GHz, 8 logical CPUs, `MemTotal` 32,702,132 kB. Filesystem: ext4 on `/dev/nvme0n1p5` (`/`), 374 G, about 8.8 G free (98%) when these runs started. Binary: `ingestprobe` debug build from this tree (`cargo build`, unoptimized). There is no release-build baseline in this pass, so these numbers are the measurement of this binary, not a performance improvement.

Probe: `hour`, 90 s, dedup batch 16, `Config::production` as adjusted by the probe (`wal_sync_every` 16, `seal_flush_rows` 2048, `seal_max_age_ms` 5000, `unsealed_max_bytes` 16 MiB, `row_group_rows` 2048). Pacing: the first 5,000 events of each 120,000 are a burst; otherwise the probe sleeps 80 ms every 200 events. Every 100th id is an intentional duplicate. Synthetic events are book, trade, or price change on `0xcond`, tokens `yes` and `no`. A book row adds two bid levels and two ask levels as JSON pairs. Directories: `/tmp/capture-v2-lat-plain1`, `plain2`, `compact1`, `compact2`. `hour` deletes its own root at start. The one-hour trees were not used as probe roots.

`p50`, `p95`, and `p99` are power-of-two histogram ceilings (`1 << slot`), so they are upper bounds of the bucket, not exact quantiles. `max_us` is the exact maximum of `push` duration. Compaction time is excluded from `push` samples and reported as `compact_ms`. The compact runs call `Store::compact_open` on the ingest thread every 30 s (`CAPTURE_V2_COMPACT_EVERY_S=30`).

| Run | Accepted | Throughput | p50 | p95 | p99 | max | RSS max | CPU | FS outputs | WAL fsyncs | Dedup fsyncs | Seals | Compact |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| plain1 | 57,817 | 639 /s | 64 µs | 8,192 µs | 8,192 µs | 363,794 µs | 92,500 KiB | 30% | 237,944 | 3,686 | 3,616 | 36 | 0 |
| plain2 | 49,303 | 544 /s | 128 µs | 8,192 µs | 16,384 µs | 279,451 µs | 90,152 KiB | 27% | 200,584 | 3,152 | 3,087 | 36 | 0 |
| compact1 | 34,167 | 373 /s | 256 µs | 16,384 µs | 16,384 µs | 413,550 µs | 96,548 KiB | 25% | 142,672 | 2,209 | 2,139 | 36 | 2,954 ms, 6 batches |
| compact2 | 34,651 | 379 /s | 256 µs | 16,384 µs | 16,384 µs | 382,237 µs | 100,656 KiB | 26% | 145,104 | 2,239 | 2,169 | 36 | 2,871 ms, 6 batches |

Throughput is accepted events divided by the probe's `elapsed_ms` (90.428 s, 90.596 s, 91.558 s, 91.508 s). File-system outputs are GNU `time -v` block-output counts, not bytes. Backpressure was 0 on all four runs. WAL bytes at shutdown were 0. Dedup directories were 401–686 KiB. Each run's directory was 788 KiB–3.4 MB.

`wal_sync_every` is 16, so a durable ack fsyncs the WAL on that interval, and the dedup batch fsyncs on its own count. Those are the fsync counts above. All four runs sealed 36 files. With a 5 s age limit and two active token shards, 90 s produces 36 seals, which is what happened. Compaction did not change that seal count on these short runs.

On this paced debug probe, ingest while `compact_open` ran accepted fewer events (373–379 /s versus 544–639 /s) and landed in a higher p50 bucket (256 µs versus 64–128 µs). The exact maximum rose from 279–364 ms to 382–414 ms. Compaction itself occupied about 2.9 s of each 91 s run. The one-hour capture, same probe family and no compaction, accepted 366 events/s over 3,600.787 s, with the p50 bucket at 256 µs and p95/p99 at 16,384 µs by the end, and did not record a maximum. That hour is a longer sample of the same paced debug probe. It is not a second implementation to compare against.

## 5. Recovery and integrity

Re-run this pass in `cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --bin ingestprobe --test forced_stop`.

| Check | Test | Result |
|---|---|---|
| Seal hash on every open, including a same-length byte flip, replacement, truncate, extend, torn `verified.jsonl`, edited seal sha, edited catalog sha | `a_same_length_rewrite_is_still_a_seal_mismatch` | **PASS** — corrupted content is rejected; `verified.jsonl` is not a skip |
| Catalog is the reader index; duplicate lines and unpublished files are ignored | `catalog_replay_ignores_duplicate_lines_and_unpublished_files` | **PASS** |
| Dedup stops at the configured ceiling | `the_id_table_grows_until_the_configured_ceiling_then_errors` | **PASS** |
| WAL sequence: first id is 0 and durable; a checkpoint ahead of both the seal watermark and the WAL refuses open; a row newer than the watermark is replayed; restarts keep the next sequence; unsynced tail is outside the recovery point | `the_first_event_in_an_empty_store_is_sequence_zero_and_durable`, `a_checkpoint_ahead_of_seals_and_the_wal_refuses_to_open`, `a_wal_row_newer_than_the_watermark_is_replayed`, `repeated_restarts_keep_assigning_the_next_sequence`, `unsynced_wal_tail_is_outside_the_recovery_point`, `wal_without_a_dedup_flush_recovers_once` | **PASS** |
| Crash injection at every existing stage, then reopen without losing the sealed event | `every_crash_point_reopens_without_losing_the_event` | **PASS** |
| `kill -9` keeps only events acked by a durable sync; process exit with a pending dedup batch recovers from the WAL once | `forced_stop` | **PASS** |
| Compaction resume after each fault stage | `an_interrupted_compaction_resumes_without_losing_events` | **PASS** |
| Open writer compacts only published seals | `an_open_writer_compacts_published_seals_without_dropping_events` | **PASS** |
| Second open of a directory the writer still holds | `compaction_waits_until_the_writer_has_released_the_directory` | **PASS** |

Crash stages in `every_crash_point_reopens_without_losing_the_event`: `before_data_write`, `during_data_write`, `after_data_sync`, `after_data_rename`, `before_seal_meta`, `during_seal_meta`, `after_seal_meta_sync`, `before_watermark`, `after_watermark`, `before_catalog`, `during_catalog`, `after_catalog_write`, `after_catalog_sync`, `before_wal_compact`, `during_wal_compact`, `after_wal_compact`.

V2 replay tests in the backend crate, excluding the hour env test: 6 passed, including refusal to fall back to `l2_capture` and the small compacted-vs-uncompacted GDSM fixture. The full backend suite was not run.

## Remaining limitations

- V1 and V2 were not captured together. Until a V1 tree exists on a machine where the mount guard can run without using the production disk, that comparison stays undone.
- This hour is a synthetic probe. It is not a Polymarket recording.
- GDSM accounting matched at the starting bankroll because the strategy did not trade. A tape that produces orders is still required before fill and position reproducibility can be claimed.
- Three of the four compaction kill points were resumed without a concurrent reader. An open file held across unlink was not tested.
- Latency is a debug, paced, 90-second sample on a 98% full ext4 volume. Histogram percentiles are bucket ceilings. A release build and a saturated ingest rate were not measured.
- `CompactReport.rows` still sums rows across passes.
- Compaction still drops adjacent identical `event_id`s without comparing payloads. This hour did not contain such a pair in the sealed data.
- The full `pommarket` test suite and a six-hour soak were not run.
- No V2 service was added to `docker-compose.capture.yml`.

## What this pass changed

- `prototype/capture-v2/src/bin/ingestprobe.rs` — records the exact maximum `push` latency and, when `CAPTURE_V2_COMPACT_EVERY_S` is set, calls `compact_open` on that interval.
- `prototype/capture-v2/src/compact.rs` — concurrent reader test across a killed compactor and two later cycles; the hour comparison now includes `bids_json` and `asks_json` and writes the mismatch count.
- This report and `docs/qa/historical-capture-v2-final-comparison.json`.

GDSM trading files, including `backend/src/gdsm/residual.rs` and `apps/user/src/app/gdsm/[id]/page.tsx`, were not edited.
