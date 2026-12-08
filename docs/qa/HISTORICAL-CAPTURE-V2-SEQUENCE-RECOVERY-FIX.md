# Historical Capture V2 — sequence recovery fix

Date: 2026-12-07. Local only. Capture V2 is not integrated, migration `0071` is not applied, and nothing was committed or deployed.

## 1. Root cause

`Wal::open` set `next_seq` from the last durable WAL record, or to `0` when that file was empty. Shutdown seals the accepted event and compaction then deletes the WAL row, because its sequence is at or below that shard’s seal watermark. The next process therefore minted `ingest_seq = 0` again.

Recovery and compaction both skip `ingest_seq <= sealed_through[shard]`. The new event was fsynced (`durable = true`) and then treated as already sealed. A later open recovered only the original sealed event.

The in-memory counter did not survive the process, and the empty WAL was not a sufficient source once compaction could remove every record.

## 2. Code change

Only `prototype/capture-v2/src/store.rs`.

`Store::recover` still loads seal files and the durable WAL. Before replaying anything it compares three durable sources:

- highest `sealed_through` slot (from validated `.seal.json` `wal_seq_end` values)
- highest `ingest_seq` still in the durable WAL
- numeric `wal.ckpt`, when that file parses

If `wal.ckpt` is strictly above both the seal watermark and the WAL high, `Store::open` returns `Error::Io("sequence sources disagree: ...")` and does not accept a new event. A checkpoint at or below that high is the normal case: it records what was already sealed. WAL rows at or below a shard watermark stay in place until compaction; they are residue, not a disagreement.

After replay, and after any recovered rows are sealed, the next sequence is one past `max(seal watermark, WAL high)`. An empty store still starts at `0`. `Wal::open` still reads the WAL so a process that crashes before recovery finishes has a provisional value; `recover` replaces it from the persisted high.

`PushOutcome.durable` is unchanged. It is still the WAL fsync result from `Wal::append` (`wal_sync_every`, age, or `wal_sync_every == 0`). The sequence rule is what makes that fsynced row recoverable: its sequence is above every watermark, so compaction will not drop it and recovery will not skip it. The acknowledgement is returned only after that fsync completes.

## 3. Regression tests

All in `store::tests` in the same file.

| Requirement | Test |
|---|---|
| A. First event in an empty store | `the_first_event_in_an_empty_store_is_sequence_zero_and_durable` |
| B. Several events before compaction | `several_events_before_compaction_keep_increasing_sequences` |
| C, D, F. Compact, empty WAL, existing seals, new event | `compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark` |
| E, I. Repeated restart, monotonic sequences | `repeated_restarts_keep_assigning_the_next_sequence` |
| G. WAL row newer than the watermark | `a_wal_row_newer_than_the_watermark_is_replayed` |
| H. Seal and checkpoint disagree | `a_checkpoint_ahead_of_seals_and_the_wal_refuses_to_open` |
| J. Every durable ack is recoverable | the compaction test, plus the abrupt-exit test |

The observed failure is `compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark`: first event is sealed, WAL length is 0, the next push is sequence `watermark + 1`, the store is dropped without shutdown, and the following open recovers that second event. Both identities are present and the sequences increase.

`an_abrupt_exit_after_a_durable_ack_is_recovered_with_the_later_sequence` repeats that setup and then runs `seq_child_exit` through `std::process::exit(0)`, so `Drop` does not run. The child writes the sequence and the durable flag only after `push` returns.

## 4. Test results

Targeted filter first (`the_first_event_in_an_empty_store`, `several_events_before_compaction`, `compaction_then_reopen`, `repeated_restarts`, `a_wal_row_newer`, `a_checkpoint_ahead`, `an_abrupt_exit`):

```
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 59 filtered out
```

The child `seq_child_exit` is included in the abrupt-exit test. On its own, with no `CAPTURE_V2_SEQ_ROOT`, it returns immediately.

Then the capture-v2 library tests and `tests/forced_stop.rs`:

```
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop -- --test-threads=8
lib:        ok. 66 passed; 0 failed; 0 ignored; 0 measured
forced_stop: ok. 2 passed; 0 failed; 0 ignored; 0 measured
```

That is the whole automated capture-v2 suite (library plus the forced-stop integration test). No hour benchmark was run. Backend tests were not run. `0071` was not applied.

## 5. Sequence continuity evidence

From the assertions that passed in `compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark` and `an_abrupt_exit_after_a_durable_ack_is_recovered_with_the_later_sequence` (`cfg()` uses `wal_sync_every = 1`):

| Observation | Value |
|---|---|
| First event `ingest_seq` | `0` |
| First `durable` | `true` |
| Seal `wal_seq_end` after shutdown | `0` |
| `ingest.wal` length after shutdown | `0` |
| Second event `ingest_seq` | `1` (`watermark + 1`) |
| Second `durable` | `true` |
| `ingest.wal` length after the second push, before the next open | greater than `0` |
| Sequences after four shutdown/reopen cycles | `0, 1, 2, 3`, each time with an empty WAL and `wal_seq_end` equal to that event |

`a_checkpoint_ahead_of_seals_and_the_wal_refuses_to_open` writes `wal.ckpt` as `50` after a seal whose watermark is `0` and an empty WAL. `Store::open` fails with `sequence sources disagree`. No new durable acknowledgement is issued.

## 6. Recovery evidence

Compaction path, drop without shutdown:

- second open reports `recovered_events = 1`
- sealed identities are `first` and `second`
- catalog order is `first` at sequence `0`, then `second` at sequence `1`

Abrupt `process::exit(0)` after the durable push:

- child record is `1 true`
- following open reports `recovered_events = 1`
- sealed identities are `first` and `second`
- catalog sequence of `second` is `1`, which is greater than `first`

Three events pushed and dropped before any shutdown recover as sequences `0, 1, 2` with identities `a`, `b`, `c`. A WAL row left above a seal watermark is replayed once at `watermark + 1`.

## 7. Remaining durability limitations

`durable = true` means the WAL record was fsynced and, with this fix, its sequence is above every seal watermark, so a later process can replay it. It does not mean the row is already in a Parquet seal or in `catalog.jsonl`.

`durable = false` is still outside the recovery point. That includes a `wal_sync_every` batch that has not reached its fsync, and a process killed before fsync. `unsynced_wal_tail_is_outside_the_recovery_point` and `kill_minus_nine_keeps_only_events_acked_by_sync_durable` still pass and still drop only that unsynced tail.

A `wal.ckpt` that does not parse as an integer is ignored. A numeric checkpoint above both seals and the WAL refuses open.

Two processes can still write the same directory. There is no lock. This change does not add one.

Capture V2 replay is not wired into backtest execution. Migration `0071` is unused. The one-hour single-process run was not repeated; it does not cover this restart case.

## 8. Repository status

- Branch: `feature/gdsm-passive-accumulation`
- HEAD: `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8`
- `main` and `origin/main`: `82aa90009dd84bffacbbab9666d894504a6752bb`
- No commit and no push.

This correction edits `prototype/capture-v2/src/store.rs` and adds this report. The existing dirty GDSM, worker, Docker, historical-backtest, and migration `0071` files were left as they were. V2 integration was not started.
