# Historical Capture V2 — replay and compaction readiness

Date: 2026-12-08. Local only. Nothing was committed, pushed, deployed, or applied to a database.

Decision: **NOT READY — BLOCKERS REMAIN**

This is not a production-readiness decision. V1 capture is still the active recorder. V2 is not the default replay source.

## 1. Repository state

The task named branch `feature/historical-capture-v2-prototype`. The checkout is `feature/gdsm-adaptive-unpaired`. HEAD matches the expected commit, so the work stayed on this tree.

- HEAD: `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8`
- `main` was not modified, committed, or pushed

This task edited:

- `prototype/capture-v2/src/store.rs`
- `prototype/capture-v2/src/catalog.rs`
- `prototype/capture-v2/src/compact.rs` (new)
- `prototype/capture-v2/src/dedup.rs`
- `prototype/capture-v2/src/lib.rs`
- `backend/src/historical_backtest/execute.rs`
- `backend/src/historical_backtest/v2_source.rs`
- `.cursor/skills/historical-data-recording/SKILL.md` (catalog and replay note)
- this report

`backend/src/gdsm/residual.rs`, `apps/user/src/app/gdsm/[id]/page.tsx`, the worker, and the other pre-existing GDSM edits were not modified by this task. Migration `0071` was not applied and was not edited.

## 2. What was implemented

Capture still writes the WAL, seals Parquet, and recovers sequences the way the previous fix described. This task adds four pieces on top of that.

**Read path.** `catalog::read_range` loads `catalog.jsonl`, checks each selected seal file, hashes it, and returns events sorted by `(timestamp_received_us, ingest_seq, event_id)`. A missing file, a hash mismatch, a seal json that disagrees with the catalog, conflicting payloads for one event id, or a hole in `ingest_seq` (when the query asks for the whole capture) is an error. An empty window (`from > to`) is an error. A window that simply contains nothing returns no events.

**Replay.** `V2_ONLY:/absolute/path` is the explicit source. Preflight reads that capture and says which market, token, or range is missing. It does not consult the V1 catalog for that arm. `run_gdsm_v2` converts loaded events to `ReplayEvent` and calls `execute::run_gdsm`, which calls `gdsm::step`. The result records source `capture_v2`, the root, the time span, the event count, and the seal count. `l2_capture` is unchanged. Bare `V2_ONLY` without a path is refused.

**Compaction.** Small seals on the same date and shard are rewritten into a new Parquet part. The order is: journal, read and hash sources, write and fsync the new part, fsync its seal json, fsync a renamed `catalog.jsonl`, then delete the sources. A crash before the catalog rename leaves the sources in place. The journal (`compact.journal`) is how the next call finishes or redoes the batch.

**Startup hashes.** The first open hashes each seal and appends `verified.jsonl`. A later open skips the hash when the recorded sha and the file length still match the seal. Replay still hashes every file it returns. A length or sha mismatch fails open.

**Dedup.** The in-memory id set grows until `dedup_max_ids` (default 32,000,000). The next new id returns `dedup capacity N reached`. An id already stored is still a duplicate. The log remains the durable copy. The cache key is still 128-bit FNV. At ten million ids the chance of a collision is about n²/2¹²⁸, which is not a reason to put SHA-256 on the ingest path. Event identity is the id string, not the cache key.

## 3. Catalog architecture

One content authority: the `.seal.json` file and the Parquet it names. `catalog.jsonl` is the index readers use. Compaction updates it with one rename after the new Parquet and seal are durable. `reconcile` can still append a seal the index missed. `verified.jsonl` is a hash cache, not a catalog. PostgreSQL `0071` is a second, unused schema. It stays unapplied so it cannot drift from the files.

## 4. Read path

`read_range` → hash check → filter → dedupe by `event_id` → sort → optional contiguous `ingest_seq` check.

`to_replay` maps `book`, `trade`, `price_change`, and `gap`. Any other event type is an error. Ordering for GDSM is the existing `ReplayEvent` order inside `run_gdsm`.

## 5. Compaction protocol

| Setting | Value |
|---|---|
| Target size | 32 MiB. A seal at or above that size is not a source. |
| Trigger | At least 4 seals on the same date and shard, each under the target. |
| Batch | At most 32 source files. |
| Publication | New part and `.seal.json` fsynced, then `catalog.jsonl` renamed into place, then sources deleted. |
| Resume | `compact.journal` stages `planned`, `published`, `catalog`. |

Readers do not care whether a catalog entry was compacted. They hash whatever path the catalog names.

Measured on a copy of the previous one-hour directory (`/tmp/capture-v2-hour-compact`, not the original):

| | Before | After |
|---|---|---|
| Seal files | 2,754 | 8 |
| Directory size | 103 MB | 67 MB |
| Events loaded | | 1,353,576 |
| First open (hash) | 7,347 ms | |
| Second open (hash skipped, still 2,754 files) | 3,860 ms | |
| Compaction | 236,809 ms, 90 batches | |
| `load_events` after compaction | 65,805 ms | |

1,353,576 is the previous hour’s 1,353,575 accepted events plus the one restart event added earlier. The batch row counter summed 3,006,109 because later batches merged outputs of earlier batches. That counter is not a unique-event count. The loaded id count is the unique-event count, and it matches the pre-compaction capture.

A day at this probe’s byte rate, packed to 32 MiB, is on the order of a few hundred files rather than ~66,000. That is an extrapolation from the 103 MB hour, not a measured day.

Interrupted compaction was tested at `before_output`, `during_output`, `after_publish_before_catalog`, and `after_catalog_before_retire`. Each child exited, the next `run_with` finished, and the ids were `e0`–`e3`. A reader running in another process during compaction was not executed. The catalog swap is a rename; that overlap is unverified.

## 6. Dedup

Test `the_id_table_grows_until_the_configured_ceiling_then_errors`: two ids fit, a repeat of the first is accepted as a known id, the third new id errors, and a reopen with the same ceiling still knows the two stored ids. Raising the ceiling on open does not drop them.

## 7. Tests

Capture V2, after these changes:

```
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop -- --test-threads=8
```

- lib: **76 passed**
- `forced_stop`: **2 passed**

Backend, only the V2 module. The other backend tests were not run:

```
CARGO_TARGET_DIR=/tmp/pom-backend-v2-target cargo test --offline --manifest-path backend/Cargo.toml --lib historical_backtest::v2_source -- --test-threads=4
```

**4 passed**, 734 filtered out. Included: no fallback to `l2_capture`, catalog-only read, bare `V2_ONLY` asks for a path, and `v2_replay_matches_the_same_events_through_gdsm_step`.

That last test loads two book events from a V2 directory, runs `run_gdsm_v2`, runs `run_gdsm` on the same converted events, and compares fingerprint, fill count, and order count. Both calls go through `gdsm::step`. It does not replay a V1 `l2_capture` tape.

## 8. Benchmarks

**Previous build, real one-hour probe** (already recorded, not re-run here): 3,601,113 ms, 1,353,575 accepted, 2,753 seals, WAL peak about 1.3 MB, WAL 0 after shutdown, RSS plateau 95,104 KiB, p99 peak 16,384 µs, backpressure 0, 103 MB. Those percentiles belong to that build.

**This build, 45-second debug probe** at `/tmp/capture-v2-synth-this-build`: accepted 28,623, duplicates 289, sealed 28,623 rows in 36 files, backpressure 0, WAL 0 after shutdown, `vm_hwm_kib` 80,328, elapsed 45,591 ms, about 1.8 MB. The probe writes p50/p95/p99 only on the 60-second sample, so this run has no percentile line. Write latency for this build is **not measured**.

**This build, copy of the real hour** (table in section 5): compaction and load times are measured. Replay throughput on that load is 1,353,576 events in 65,805 ms, about 20,600 events/s of single-threaded decode plus hash, debug, one process. That is a load time, not a trading-step time.

## 9. V1 / V2 comparison

| Check | Result |
|---|---|
| Same converted events, two `run_gdsm` calls | Fingerprint, fills, and orders matched. Tested. |
| V2 catalog versus direct `load_events` | The replay test loads through `read_range` / `load_events`. Tested on the two-event fixture. |
| A real V1 `l2_capture` tape versus V2 | Not run. The hour data was produced by the V2 probe. There is no paired V1 recording of those events. **Blocked.** |

`l2_capture` preflight still requires CLOB L2 and still uses the V1 catalog. Empty sources stay on that path.

## 10. Acceptance criteria

| # | Criterion | Status |
|---|---|---|
| 1 | Continuous recording | The previous hour and a 45 s run on this build both sealed every accepted row. |
| 2 | Sequence recovery after abrupt exit | Covered by the existing sequence tests, which passed again. |
| 3 | Single writer | Existing flock tests passed again. |
| 4 | Compaction keeps every accepted event | Hour copy loaded 1,353,576 events, matching the pre-compaction count. |
| 5 | Compaction survives interruption | Four fault stages recovered `e0`–`e3`. |
| 6 | Startup does not hash every seal every time | Second open skipped hashes (7,347 ms → 3,860 ms) and still walked 2,754 seal files. Open after the tree was 8 files was not timed separately. |
| 7 | Dedup does not fail silently at 2,097,152 | Grows until the configured ceiling, then errors. Tested at a ceiling of 2. |
| 8 | One catalog architecture | File seal + `catalog.jsonl`. `0071` unused. |
| 9 | `V2Only` loads real bytes | Tested on a fixture. The hour copy was loaded by `load_events`, not by a GDSM run. |
| 10 | GDSM replay from V2 | `run_gdsm_v2` on two book events. Not run on the hour dataset. |
| 11 | Uses `gdsm::step` | `run_gdsm_v2` calls `run_gdsm`. No second engine. |
| 12 | V2 and legacy results match on equivalent input | Matched for the converted V2 events. **Blocked** for a V1 tape. |
| 13 | Bad data is an error | Missing and corrupt Parquet fail open. Hash mismatch fails `read_range`. |
| 14 | Relevant tests pass | Capture-v2 lib 76 and forced-stop 2 passed. Backend V2 module 4 passed. The rest of the backend suite was not run. |
| 15 | Benchmarks | Compaction and the 45 s capture are measured. **p50/p95/p99 on this build were not sampled.** |

## 11. Verdict

**NOT READY — BLOCKERS REMAIN**

The read path, the explicit V2 source, compaction, and the hash cache are in the tree and covered by the tests above. They are not a reason to switch capture or replay defaults.

Still blocked:

- No comparison against a real V1 `l2_capture` tape.
- GDSM was not run on the compacted hour dataset.
- A reader overlapping compaction was not run.
- Write-latency percentiles were not recorded for this build.
- The second open of an uncompacted 2,754-file tree still costs 3.9 s of directory work.
- The full backend test suite was not run.

Do not integrate, migrate, deploy, commit, or push from this report.
