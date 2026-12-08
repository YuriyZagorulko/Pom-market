# Historical Capture V2 — Bounded Memory, Continuous Sealing, WAL, Catalog

Local prototype only. Nothing was committed, pushed, deployed, or applied to a database.

## Verdict

`READY FOR NEXT INTEGRATION REVIEW`

This does not authorize production, a default switch to V2, or applying `0071_capture_v2_catalog.sql`.

## Initial repository state

| Item | Value |
| --- | --- |
| Branch at start | `feature/historical-capture-v2-prototype` |
| HEAD then and now | `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8` |
| `main` at the previous inspection | `82aa90009dd84bffacbbab9666d894504a6752bb` |
| Staged diff | empty |
| Commit / push | none |

At the end of the task the working branch name was `feature/gdsm-passive-accumulation` at the same HEAD. Additional GDSM and worker files were dirty that this task did not edit and did not revert. Unrelated files left untouched include `backend/src/gdsm/**`, `backend/src/bin/worker.rs`, `docker-compose.dev.yml`, the three backend Dockerfiles, both skill files, and `docs/qa/GDSM-1-HOUR-PRODUCTION-SUPERVISED-RUN-REPORT.md`.

V2 edits are in `prototype/capture-v2/` and `backend/src/historical_backtest/v2_source.rs`.

## Root causes

The previous hour sealed nothing until exit because `serve_seal` wrote a shard only after 32 MiB of raw payload, and the sealer blocked on `recv()` when idle. About 200 bytes per event never reached 32 MiB, so 182,600 events stayed in memory. RSS went from about 63 MB to 212 MB (VmHWM 246,964 KiB). The WAL grew to about 151 MB because watermarks never moved, and fsync of that file put the final p99 bucket at 524,288 µs. Backpressure did not run: the only limits were a short channel and a row cap, and the sealer accepted every row into an unbounded map.

Two further causes showed up after sealing was fixed:

1. Publishing each seal reread the whole catalog and fsynced `committed.ids`. That cost grew with the number of files, and the cumulative p99 bucket climbed back to 524,288 µs over an hour even though RSS and the WAL stayed small.
2. The fixed 128 KiB bloom saturated. A hit then scanned the whole dedup log. Lookups got slower as the log grew. The p99 bucket climbed again (8,192 → 131,072 within 10 minutes) while p50 stayed small, which is what a false-positive scan looks like.

The final design removes those scans from the hot path. The measured hour below is the one that ran after both fixes.

## Lifecycle and acknowledgement

`ingest → validate → WAL append → WAL fsync → dedup note → shard buffer → seal thread → parquet + .seal.json → shard watermark → catalog.jsonl → WAL compaction → replay`

| State | What the caller can assume |
| --- | --- |
| `push` returned `Ok` | The event has an `ingest_seq` and is in the WAL buffer. `PushOutcome.durable` is true only if that append was fsynced. |
| `PushOutcome.durable` or `sync_durable` | The event is inside the `wal.durable` prefix. A crash recovers it. This is not sealing and not catalog publication. |
| Dedup flush | At most 16 ids or about 1 second later, the id is in the checksummed log. Until then the WAL is the copy recovery uses. A bloom bit is not proof. |
| `.seal.json` durable | `sealed_through[shard]` may advance. Compaction may drop a WAL row only when `ingest_seq <=` that shard's watermark. |
| `catalog.jsonl` | Readers can see the shard. The log is rebuilt from `.seal.json` if it is missing or torn. |

`Error::Backpressure` is returned before the WAL append. The event is not accepted and must not move a trade cursor.

## Sealing

The seal thread wakes on a message or every 200 ms. Age uses `Instant` on that thread, so a quiet shard seals with no further push. Persisted timestamps are the event's own timestamps.

Production defaults (`Config::production`):

| Trigger | Default |
| --- | --- |
| Per-shard raw payload | 8 MiB |
| Buffered rows | 2,048 |
| Oldest buffered event | 5,000 ms, monotonic |
| Aggregate unsealed payload | 16 MiB, including bytes already handed to the sealer |
| Outstanding WAL | 32 MiB, then backpressure if compaction cannot shrink it |
| Shutdown | `Finish` seals the remainder |

`Config::new` keeps a 30 s async age and a 64 MiB cap so existing synchronous tests keep `max_age_us`. The sync writer still seals on the open part's `max_age_us`.

Order: bounded batch, temp parquet, fsync, rename, directory fsync, `.seal.json` via a temp file and fsync, watermark, catalog append, WAL compaction when the WAL is over 256 KiB or on `checkpoint` / `shutdown`. A failed seal puts the batch back and does not move the watermark.

Age tolerance: one 200 ms wake plus the fsync. The low-rate probe uses a 500 ms age and allows 2,000 ms. It sealed all 12 events in 1,045 ms. In the final hour the oldest unsealed age peaked at 4,997 ms, under the 5,000 ms setting.

## What holds payload bytes

| Structure | Bound | Released when |
| --- | --- | --- |
| Per-shard ingest buffer | `max_buffered_rows` and the 16 MiB aggregate | Moved into the seal channel |
| Seal channel | 2 messages by default | The sealer receives them |
| Sealer pending map | row, byte, age, and the 16 MiB aggregate | After the parquet and `.seal.json` are durable |
| In-flight seal | one batch per shard being written | When `seal_rows` returns |
| Dedup hot set | 4,096 ids | Flushed; not payloads |
| Dedup id cache | 2^21 slots of 16-byte keys, allocated up front | Not event bodies. Rebuilt from the log on open |
| Dedup blooms | 128 KiB + 128 KiB, hints only | Fixed |
| WAL buffer | 1 MiB, synced every 16 appends or 1 s | — |
| Catalog | one JSON line per seal, no payload | — |

`unsealed_bytes` is payload bytes, not RSS. An accepted batch can sit above the cap until its seal finishes. The next `push` is `Backpressure` until the counter drops. Events are not dropped.

The id cache is why RSS sits near 91 MB instead of the old 23 MB process size. It is reserved once (`HashSet::with_capacity(1 << 21)`) and stores a 128-bit key, not the event. Past 2^21 flushed ids the table resizes. Payload caps do not change.

## Backpressure

Before accepting an event the store flushes shard buffers into the seal channel, then refuses the push if unsealed payload or the WAL is over its cap. The ingest path does not hold the sealer gate. A full channel returns `Backpressure` instead of waiting on the sealer. `StoreStats.backpressure_events` counts refusals.

`ingestprobe pressure` held the sealer gate: 6 events accepted, 34 backpressure results, then 20 resumed and 26 sealed after the gate was released. `unsealed_byte_limit_backpressures_then_resumes` covers the same contract in-process.

The final hour did not trip backpressure. Ingest stayed under the caps (unsealed peak 281,330 bytes, WAL peak 1,562,013 bytes). That is the cap working, not a missing check.

## WAL

Compaction still drops a record only when that shard's durable watermark covers `ingest_seq`. It rewrites the durable prefix to `ingest.wal.tmp`, fsyncs it, writes `wal.durable.next`, then renames. Open adopts `wal.durable.next` when the file length matches, and otherwise ignores it. Bytes past `wal.durable` are still truncated on open so a later sync cannot promote a killed tail.

Compaction runs when the WAL exceeds 256 KiB, and on `checkpoint` and `shutdown`. The final hour's WAL peaked at 1.56 MB and was 0 bytes after shutdown. Dedup batch 16 is unchanged.

The earlier p99 climb was not "a large WAL" by itself. It was fsync and full-file scans whose cost grew with total bytes and total ids. After those scans were removed, the p99 bucket moved from 8,192 µs to 16,384 µs in the first minutes and stayed at 16,384 µs for the rest of the hour. Those numbers are upper edges of power-of-two buckets, not interpolated percentiles.

## Catalog

`.seal.json` is the source of truth. `catalog.jsonl` is the reader index. `load` skips a torn line and collapses duplicate sha256 values. `reconcile` appends any seal the log does not name. The hot path appends one line and fsyncs the file; it does not reread the log or walk the tree. Directory fsync happens when the catalog file is created. Open reconciles, then remembers published hashes so a retry does not scan.

`0071_capture_v2_catalog.sql` was not applied and was not rewritten.

## Crash matrix

Each point calls `process::exit(99)` in a child of the test harness. The parent reopens and checks that event `kept` is sealed once and published once. `tests/forced_stop.rs` still uses a real process exit and `kill -9`.

| Point | Exits |
| --- | --- |
| before_data_write | before the parquet writer closes |
| during_data_write | after close, before fsync |
| after_data_sync | after the temp parquet fsync, before rename |
| after_data_rename | after the parquet rename |
| before_seal_meta | before `.seal.json` |
| during_seal_meta | partial `.seal.json` temp file |
| after_seal_meta_sync | after `.seal.json` is published |
| before_watermark | before `sealed_through` advances |
| after_watermark | after the in-memory watermark |
| before_catalog | catalog opened, line not written |
| during_catalog | before the line is written |
| after_catalog_write | line buffered, not fsynced |
| after_catalog_sync | catalog line fsynced |
| before_wal_compact | before the compacted file replaces the WAL |
| during_wal_compact | compacted temp fsynced, original WAL still in place |
| after_wal_compact | new WAL renamed, `wal.durable.next` present, `wal.durable` not yet replaced |

## Replay

`classify` is unchanged. Empty sources and `l2_capture` stay V1. `V2_ONLY` or a path containing `capture_v2` selects V2. Mixing the two is an error. `load_v2` reads `catalog.jsonl` only. A missing catalog still says it will not fall back to V1. An unpublished parquet file is invisible. Duplicate catalog lines do not duplicate events. GDSM files were not edited.

## Benchmarks

Previous directories were not overwritten: `/tmp/capture-v2-bench`, `/tmp/capture-v2-hour`, `/tmp/capture-v2-batch-*`, `/tmp/capture-v2-rss`.

Machine-readable summary: `/tmp/capture-v2-bench-bounded/summary.json`.

| Scenario | Result |
| --- | --- |
| Low-rate, 500 ms age, 12 events, 4 shards | All 12 sealed during the run in 1,045 ms. WAL 0 after checkpoint. |
| Sealer held, then released | 6 accepted, 34 backpressure results, 20 resumed, 26 sealed. |
| Seal forced to fail | Watermark stayed 0. Reopen replayed the WAL event. |
| 20k burst, batch 16, debug | 19,600 accepted, 24 seal files, VmHWM 23,992 KiB, WAL 0 after shutdown, p99 bucket 8,192 µs. |
| Previous 20k batch-16 debug | 24.5 s, VmHWM 41,856 KiB, p99 bucket 16,384 µs, seals only at shutdown. |
| Diagnostic hour before the catalog/dedup fixes | RSS flat near 23 MB and WAL under 2 MB, but p99 climbed to 524,288 µs. Not a pass. Kept at `/tmp/capture-v2-hour-bounded` and `/tmp/capture-v2-hour-flat`. |
| Final hour | Below. |

The 20k run took 31.3 s versus the old 24.5 s because it now fsyncs a seal about every 2,048 rows.

### Final hour

Debug `ingestprobe hour /tmp/capture-v2-hour-final 3600 16`. Exit code 0. 60 one-minute samples. Same probe shape as the old hour (batch 16, bursts, about one duplicate in 100). Production seal defaults.

| | Previous hour | Final hour |
| --- | --- | --- |
| Accepted | 182,600 | 1,267,239 at t=3600, still ingesting at ~350/s |
| Sealed during the run | 0 until exit | 1,266,071 rows / 2,747 files at t=3600; 2,751 seals and catalog lines after shutdown |
| WAL | ~151 MB | peak 1,562,013 bytes; 0 after shutdown |
| Unsealed payload | the whole accepted set | peak 281,330 bytes |
| Oldest unsealed | until exit | peak 4,997 ms |
| RSS | 63 MB → 212 MB | 83 MB at t=60, 91.9 MB at t=120, 93.2 MB from t=2460 through t=3600 |
| VmHWM | 246,964 KiB | 93,228 KiB |
| p50 bucket | 64 µs at the end, after the stall | 256 µs |
| p99 bucket | 524,288 µs and still climbing | 8,192 µs at t=60, 16,384 µs from t=660 through t=3600 |
| Backpressure | 0, caps not enforced | 0, because unsealed and WAL stayed under the caps |
| Throughput | fell toward a stall | ~350 accepted/s from t=660 through t=3600 |

RSS rose about 1.3 MB from t=120 to t=3600 while accepted count grew by about 1.2 million. That is the id-table pages settling, not a payload copy of the accepted set. `unsealed_bytes` stayed under 300 KB the whole hour.

## Tests

```
cargo fmt --manifest-path prototype/capture-v2/Cargo.toml -- --check
```

Exit 0.

```
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop
```

Exit 0. Lib 58 passed, 0 failed. `forced_stop` 2 passed: `process_exit_with_a_pending_dedup_batch_recovers_from_the_wal_once`, `kill_minus_nine_keeps_only_events_acked_by_sync_durable`.

```
cargo check --offline --manifest-path prototype/capture-v2/Cargo.toml --all-targets
```

Exit 0.

```
CARGO_TARGET_DIR=/tmp/pom-backend-v2-target cargo test --offline --manifest-path backend/Cargo.toml --lib historical_backtest::v2_source
```

Exit 0. 2 passed, 714 filtered: `v2_does_not_fall_back_to_l2_capture`, `v2_replay_reads_the_published_catalog_only`.

`ingestprobe` has no unit tests. Its scenarios were the commands above.

## How the bound is enforced

The sealer closes a shard on rows, bytes, or age, and closes shards when the shared payload counter exceeds 16 MiB. The counter increments when bytes enter the seal channel and decrements when the seal finishes. The next `push` reads it and returns `Backpressure` before appending to the WAL. The WAL is compacted once it passes 256 KiB, and a WAL over 32 MiB that cannot be compacted refuses new events. Dedup lookups use the fixed-size key table rebuilt from the log, so a saturated bloom cannot turn into a scan of a growing file.

## Known limitations

- The catalog is a local file. Postgres `0071` is not applied.
- V2 replay is opt-in. Empty sources and `l2_capture` stay on V1.
- Figures are from a debug build. The p99 value is a histogram bucket edge.
- The id table is 2^21 slots. A longer run that exceeds that resizes it once.
- No power-loss test and no filled-disk test. Crash coverage is `exit` at the 16 points plus the existing `kill -9` test.
- The historical-data skill was not edited. That file already had unrelated local changes.
- The final git branch name differed from the branch at the start. HEAD did not move. Extra GDSM edits that appeared during the run were left as they were.
