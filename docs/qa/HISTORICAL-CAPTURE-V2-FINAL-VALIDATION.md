# Historical Capture V2 — final validation

Date: 2026-12-08. Local only. Nothing was committed, pushed, deployed, or applied to a database.

Decision: **NOT READY — BLOCKERS REMAIN**

This is not a production-readiness decision. V1 capture is still the recorder that production runs. V2 is not the default replay source.

## A. Repository state

- Branch: `feature/gdsm-adaptive-unpaired`
- HEAD: `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8`
- `main` was not moved

This task edited:

- `prototype/capture-v2/src/store.rs`
- `prototype/capture-v2/src/catalog.rs`
- `prototype/capture-v2/src/compact.rs`
- `backend/src/historical_backtest/v2_source.rs`
- `.cursor/skills/historical-data-recording/SKILL.md`
- this report
- `docs/qa/historical-capture-v2-equivalence.json`

`backend/src/gdsm/residual.rs`, `apps/user/src/app/gdsm/[id]/page.tsx`, the worker, and the other pre-existing GDSM edits were left as they were. `backend/src/historical_backtest/execute.rs` was not edited in this pass. Migration `0071` was not applied and was not edited.

The working tree still contains those unrelated modifications. `git diff --stat` against HEAD reports 26 files, 2197 insertions, 236 deletions. `prototype/`, `v2_source.rs`, and the QA reports are untracked, so that stat does not include them.

## What changed in this pass

Two defects found while validating were fixed, each with a regression test.

**Same-length corruption.** `Store::open` used to skip the hash when `verified.jsonl` named the seal's sha and the file length still matched. A one-byte overwrite of the same length was invisible. An open now hashes every seal. `verified.jsonl` is only a record of hashes already computed. A torn last line in that file does not grant trust.

**Readers during compaction.** A reader that had loaded the old catalog could see the seal file disappear and treat that as a hard error, or could observe a mix if it kept going. `read_range` now keeps one catalog snapshot per attempt. If the parquet or its `.seal.json` disappears, that attempt is thrown away and the catalog is loaded again, up to eight times. The two snapshots are not merged. After eight misses the call returns `published shard is missing`. Readers do not take the directory lock, so they do not wait behind the writer.

## B. V1 / V2 comparison

**Blocked.** `/mnt/pommarket-clob` is not mounted. A search under the home directory, `/opt`, `/srv`, and Docker volume paths found no `dataset=l2_capture` tree and no local parquet archive. There is no real V1 tape on this machine to compare.

No synthetic tape was used in its place. The machine-readable record is `docs/qa/historical-capture-v2-equivalence.json`.

The V2 hour directories that do exist were produced by `ingestprobe`. They are paced synthetic events, not a Polymarket recording.

## C. Compaction equivalence

### Hour tapes, event identity

| | Uncompacted | Compacted |
|---|---|---|
| Path | `/tmp/capture-v2-hour-postfix` | `/tmp/capture-v2-hour-compact` |
| Events | 1,353,576 | 1,353,576 |
| Identity, order, payload | equal | equal |
| Books / books with no bid-ask levels | 27,346 / 27,346 | same stream |
| Trades | 34,182 | same stream |
| `price_change` | 1,292,047 | same stream |
| Other | 1 (`postfix-restart` gap) | same stream |
| Tokens | 31 | same stream |
| Received span | `1700000000000000` … `1700000001367246` | same stream |

Compared fields: event id, ingest sequence, received timestamp, event type, condition id, token id, price, size, side, raw payload. The paired load finished in 144.8 s. No difference to categorize.

`condition_id` is empty on the probe rows. The one populated condition id is `cond`, from the earlier restart event. That is a property of the probe, recorded here so it is not mistaken for a market universe.

### GDSM on those hour tapes

Both runs stopped in `to_replay` before `gdsm::step`:

```
left ev-0 has no book levels
right ev-0 has no book levels
```

`ev-0` is the first event. The probe writes `event_type=book` and leaves `bids_json` and `asks_json` empty. The attempt loaded the catalogs and then refused the conversion. It took 148 s for the pair. Decisions, fills, inventory, and PnL were not produced, because the engine was not entered. GDSM rules were not changed to make this tape fit.

### GDSM on a tape the converter accepts

`compacted_and_uncompacted_v2_tapes_match_through_gdsm_step` writes four book events with bid and ask levels for tokens `yes` and `no` on condition `c1`, copies the directory, compacts the copy, and runs both through `run_gdsm_v2`.

Shared configuration: capital 10000, `paper_10k`, `QuoteMode::Simultaneous`, `SimMode::Conservative`, slippage 0, latency 0, `ReplayIntegrityMode::GapAware`, no step cap.

The two `HistoricalReport` values were equal, including fingerprint, orders, fills, partial fills, merges, inventory view, realized PnL, unrealized PnL, and final capital. Fill, order, and merge vector lengths on `EngineState` were equal. Both calls go through `execute::run_gdsm` → `gdsm::step`.

This fixture is four synthetic books. It is the compaction check for the engine. It is not a replay of the hour tape and not a V1 tape.

## D. Concurrency

| Scenario | Result |
|---|---|
| Reader loads the catalog, compaction retires those files before the reader opens them, reader tries again | Events `e0`–`e3` preserved. One catalog line remains. A later open succeeds. |
| Three readers call `read_range` while one compaction runs | Every successful read had the same eight ids. No error. Final load and a later open match. |
| `Store::compact_directory` while that process still holds the writer lock | Returns immediately: `capture directory … is owned by another process`. Measured at 0 ms during the 180 s probe. |
| Catalog rewrite | `publish_replacement` writes `catalog.jsonl.next`, fsyncs, and renames. Readers open `catalog.jsonl` only. |

There is no reader lease. The guarantee is: one attempt, one catalog snapshot; a missing source retries the whole snapshot; sources are deleted only after the renamed catalog no longer names them. A reader that cannot see a stable snapshot after eight attempts gets an error rather than a partial tape. Readers are not blocked on the writer lock.

## E. Integrity

`a_same_length_rewrite_is_still_a_seal_mismatch` opens a valid seal, writes `verified.jsonl`, then:

| Change | Open | Read |
|---|---|---|
| Flip one byte, same length | `seal mismatch` | `seal hash mismatch` |
| Replace the file with a same-length buffer | `seal mismatch` | |
| Truncate | `seal mismatch` | |
| Append one byte | `seal mismatch` | |
| Torn trailing line in `verified.jsonl`, file restored | open succeeds | |
| Edit the seal json sha | `seal mismatch` | |
| Edit the catalog sha, file restored | | `seal hash mismatch` |

The cache has no immutable file identity. Device, inode, and timestamps can stay the same across an overwrite or can be restored, so they are not used as a skip. The hash of the bytes is the check. `describe` still compares length only; replay and open hash.

Remaining assumption: a hash match means the file bytes equal the seal that was published. It does not prove who wrote the file.

## F. Performance

Debug `ingestprobe`, this build, synthetic paced workload (the probe sleeps outside its burst window). Directory `/tmp/capture-v2-final-latency`. Wall time 180,846 ms.

| Metric | Measured |
|---|---|
| Generated / duplicates / accepted | 101,354 / 1,013 / 100,341 |
| Accepted throughput | 100,341 / 180.846 s = 555 events/s on this paced probe |
| p50 / p95 / p99 at 60 s | bucket ceiling 64 / 8,192 / 8,192 µs |
| p50 / p95 / p99 at 120 s | 64 / 8,192 / 8,192 µs |
| p50 / p95 / p99 at 180 s | 64 / 8,192 / 16,384 µs |
| Separate maximum latency | not recorded; the probe only stores power-of-two buckets |
| WAL at 60 / 120 / 180 s, then after shutdown | 1,364,826 / 734,243 / 888,102 / 0 bytes |
| Seals at shutdown | 140 parquet files, directory 5,812,633 bytes |
| Backpressure | 0 |
| RSS at 60 / 120 / 180 s | 86,552 / 90,592 / 92,764 KiB |
| Peak RSS (`vm_hwm`) | 93,304 KiB |
| CPU | `utime+stime` deltas 1,764 / 1,817 / 1,461 ticks per 60 s sample |
| Compaction while the writer was alive | refused in 0 ms by the directory lock |
| Compaction after shutdown | 13,829 ms, 8 batches, final unique events 100,341 |
| Compaction row counter | 196,159. That counter adds each batch's output and counts events again when a later batch merges an earlier output. The loaded id count is the unique count. |
| Parquet files / directory after compaction | 4 files, 4,806,790 bytes |
| Open after that compaction | 451 ms, then 448 ms. Both hash. |

Hour directories, this build, hash on every open:

| Tree | Seals | First open | Second open |
|---|---|---|---|
| `/tmp/capture-v2-hour-postfix` | 2,754 | 7,399 ms | 7,419 ms |
| `/tmp/capture-v2-hour-compact` | 8 | 6,181 ms | 5,886 ms |

The second open is no longer cheaper. Skipping the hash was the defect above. The 8-file tree is still several seconds because the hash covers the bytes, about 67 MB.

Replay load of the hour pair is the 144.8 s compare above. That is decode plus hash, not `gdsm::step`.

The 180 s run is the longest capture executed on this build in this pass. RSS was still rising at the last sample. That is not a long-run stability result. The older one-hour probe remains a previous build.

## G. Recovery

These ran in this build's suite (`cargo test --lib --test forced_stop`: 82 lib tests, 2 `forced_stop` tests, all passed).

| Case | Test | Status |
|---|---|---|
| Abrupt `process::exit` | `an_abrupt_exit_after_a_durable_ack_is_recovered_with_the_later_sequence`, `process_exit_with_a_pending_dedup_batch_recovers_from_the_wal_once` | passed |
| `kill -9` | `kill_minus_nine_keeps_only_events_acked_by_sync_durable`, `a_killed_owner_releases_the_directory_and_one_racer_wins` | passed |
| WAL recovery | `crash_before_seal_replays_the_wal_and_discards_the_temp_file`, `wal_without_a_dedup_flush_recovers_once` | passed |
| Unsynced tail | `unsynced_wal_tail_is_outside_the_recovery_point` | passed |
| Seal missing or corrupt | `a_seal_whose_parquet_is_missing_or_corrupt_refuses_to_open`, `a_same_length_rewrite_is_still_a_seal_mismatch` | passed |
| Compaction interrupted at four stages | `an_interrupted_compaction_resumes_without_losing_events` | passed |
| Catalog publication / source retirement | those stages are `after_publish_before_catalog` and `after_catalog_before_retire` | passed |
| Dedup ceiling | `the_id_table_grows_until_the_configured_ceiling_then_errors` | passed |
| Stale lock file, no holder | `a_second_open_of_the_same_directory_fails_until_the_owner_drops` | passed |
| Second writer | same test, plus the live probe's lock refusal | passed |
| Sequence continues | `repeated_restarts_keep_assigning_the_next_sequence`, `compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark` | passed |

`durable=true` is the WAL fsync (`wal_sync_every`, age, or an explicit sync). An event still sitting in the unsynced tail is outside the recovery point. `kill -9` keeps the fsynced prefix.

## H. Tests

Capture V2 lib: **82 passed**. `forced_stop`: **2 passed**.

Backend, `historical_backtest::v2_source` only: **6 passed**, 734 other backend tests not run. The six include the V1/V2 classify checks, the two-event `gdsm::step` comparison, and the compacted-versus-original report comparison.

## Acceptance

| # | Criterion | Status |
|---|---|---|
| 1 | Real V1 and V2 comparison has no unexplained differences | **BLOCKED.** No V1 `l2_capture` dataset is on this machine. |
| 2 | Uncompacted and compacted hour tapes produce identical GDSM results | **NOT VERIFIED.** Event streams match. GDSM refuses both at `ev-0 has no book levels`. A four-event book fixture does match, and that fixture is not the hour. |
| 3 | Concurrent readers stay consistent during compaction | **VERIFIED** on the synthetic tests in section D. |
| 4 | Same-size modification is detected | **VERIFIED.** |
| 5 | Integrity check stays a hash | **VERIFIED.** The length cache no longer skips it. |
| 6 | Write-latency percentiles measured | **VERIFIED** as histogram bucket ceilings on the 180 s debug probe. A separate maximum was not stored. |
| 7 | Recovery tests pass | **VERIFIED** for the matrix in section G. |
| 8 | Dedup exhaustion is an explicit error | **VERIFIED.** |
| 9 | No silent loss or duplication in the runs above | **VERIFIED** for the hour identity compare and the 180 s capture (100,341 accepted, 100,341 loaded after compaction). |
| 10 | Existing V1 replay behavior unchanged | **NOT VERIFIED** by a full backend run. This pass did not edit `execute.rs`. The V2 tests still show an `l2_capture` preflight does not take the V2 reason. |
| 11 | Relevant tests pass | Capture-v2 suite passed. The rest of the backend suite was not run. |
| 12 | Repository state documented | This section. |

## Verdict

**NOT READY — BLOCKERS REMAIN**

Implemented and tested here: hash-on-open, reader retry across a catalog rename, writer lock against compaction, and identical GDSM reports for a small valid book tape before and after compaction.

Verified on the synthetic hour: the compacted tree has the same 1,353,576 events as the uncompacted tree.

Not verified: GDSM decisions on that hour, because the probe's book rows have no levels. Blocked: a real V1 `l2_capture` comparison, because the archive is not on this machine.

Do not integrate, migrate, deploy, commit, or push from this report.
