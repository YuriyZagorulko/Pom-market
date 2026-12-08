# Historical Capture V2 — remaining migration blockers

Date: 2026-12-08. Local repository only. Nothing was committed, pushed, deployed, or applied to a database. Migration `0071_capture_v2_catalog.sql` was not applied. V2 was not made the default source. Production storage was not mounted or modified. The V1 mount guard was not bypassed. Existing capture trees, including `/tmp/gdsm-validation` and the one-hour V2 tapes, were left in place.

Branch: `feature/gdsm-adaptive-unpaired`. HEAD at the start of this pass: `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8`.

**Migration recommendation: do not make V2 the default source.** A local V1 archive exists. A V2 capture of those same markets and timestamps does not. This pass does not establish a different migration criterion. Paired V1/V2 evidence is still required.

## Results

| Item | Result |
|---|---|
| Authorized local V1 dataset found | **YES** — read-only validation copy, not the production mount |
| Paired V1/V2 comparison of the same markets and interval | **NOT TESTED** — no independent V2 capture of that interval |
| Open file held across catalog publish and source unlink | **PASS** |
| Open file held across each compaction interrupt stage | **PASS** |
| Scripted GDSM replay with orders, partial fills, a sell, inventory, and bankroll identity, compacted vs uncompacted | **PASS** |
| Compaction moved off the ingest thread | **not implemented** — the current lock and catalog publisher make a second writer unsafe |
| Release-build latency on a disk with free-space headroom | **BLOCKED** — 8.3 GB free on the only writable disk; minimum is 20 GB |
| Compaction write failure before the catalog changes | **PASS** for `EFBIG` on an isolated copy. That run is not `ENOSPC` |
| Disk-space preflight before a new compaction journal | **PASS** — injected low-space cases in section 7.1 |
| Real filesystem `ENOSPC` during compaction, then recovery | **PASS** — section 7.2. Usable space reached 0, `write` returned errno 28, the catalog and source seals stayed, and the same seals compacted after space was freed |
| End-to-end readiness to enable V2 | **not ready** — section 10. Capture recovery passed; 30-market / one-month / HDD retention is absent; a replay window with no seal returns zero events |
| Paired capture started | **not started** — plan only |

## 1. V1 dataset availability

`/mnt/pommarket-clob` is not mounted. This pass did not create it, did not mount the production disk, and did not change the UUID check in `backend/src/clob_capture/mount_guard.rs`.

A local V1 tree is already on this machine:

| Fact | Value |
|---|---|
| Path | `/tmp/gdsm-validation/archive` |
| Size | 3.4 GB |
| Layout | `v1/provider=polymarket_clob/dataset=l2_capture/` |
| Parquet parts | 25,319 |
| Condition directories | 14 |
| Dates present | 2026-11-30 through 2026-12-05 |
| Catalog | `catalog/index.json` |
| V2 files in that tree | none |

The historical-data skill describes this path as the read-only validation copy used for the V1 archive audit. It was not rewritten. It is not the production HDD.

There is no `capture_v2` tree for those 14 conditions over that date range. The V2 trees under `/tmp` are synthetic probes (`0xcond` and test fixtures). Re-encoding the V1 parquet into V2 would be a conversion of one recording, not a second capture of the same markets. That conversion was not done.

**External prerequisite for the paired comparison:** an independent V2 capture of the same condition ids and the same receive-time window, taken without mounting production and without disabling the V1 disk-identity check. Until that capture exists, event order, timestamps, sequence continuity, book levels, duplicates, and missing events between V1 and V2 stay unmeasured.

## 2. Open-file unlink

Tests in `prototype/capture-v2`, both passed this pass.

`an_open_file_keeps_its_bytes_after_the_source_is_unlinked`

1. Four seals are published.
2. The test opens every catalogued parquet and reads it through that file descriptor.
3. Compaction publishes a replacement catalog and unlinks the source paths.
4. Each descriptor is read again from offset 0. The bytes match the pre-unlink read.
5. Decoding those bytes yields the original event ids.
6. A new `load_events` on the replacement catalog returns the same ids.
7. The new catalog entries name files that still exist, and they are not the unlinked sources.

`an_open_file_survives_each_compaction_interrupt_stage`

The same held descriptors were checked at each existing fault:

- `before_output`
- `during_output` (this fault exits before `seal_rows`, not inside a parquet write)
- `after_publish_before_catalog`
- `after_catalog_before_retire`

After the child process stops, the open descriptors still return the original bytes. After `run_with` resumes, the source paths are gone, the descriptors still return those bytes, and the published catalog loads the original ids.

The catalog remains the index a new reader opens. The held descriptor is the previous inode, which Linux keeps alive for that process after unlink. The test does not merge the old inode with the new catalog.

## 3. Trading replay

`historical_backtest::v2_source::tests::scripted_trades_match_after_compaction` passed (3.75 s on the second run).

The fixture is a 19-event V2 tape for one synthetic market, `cond-trade`, tokens `yes` and `no`. Books are `0.40/0.42` and `0.50/0.52` with size 1000. Sell prints at `0.39` and `0.49` fill the resting bids, first as a short print and then as the remainder. About 30 days later the same books are published again and a buy print lifts a residual ask. `run_gdsm_v2` calls `run_gdsm` → `gdsm::step`.

Config is `paper_10k()` with one admission flag: `all_binary = true`. The synthetic condition has no geopolitics tag, and `screen_meta` would reject it otherwise. Clip size, pair cost, edge, fees, horizons, and residual policy stay on the `paper_10k` values. Quote mode is `Simultaneous`. Sim mode is `Conservative`. No GDSM trading source file was edited.

| | Uncompacted | Compacted | Second replay of the uncompacted tree |
|---|---:|---:|---:|
| Events | 19 | 19 | 19 |
| `HistoricalReport` | equal to the other two | equal | equal |
| Fills | 5 | 5 | 5 |
| Partial fills | 3 | 3 | 3 |
| Orders | 5 | 5 | 5 |
| Sell orders placed | 1 | 1 | 1 |
| Merges | 2 | 2 | 2 |
| Realized PnL | 9.75 | 9.75 | 9.75 |
| Bankroll field | 10000 | 10000 | 10000 |
| YES shares left | 17 | 17 | 17 |
| NO shares left | 0 | 0 | 0 |
| `capital.identity_ok()` | true | true | true |

The YES buy fill is earlier than the NO buy fill. A sell order is filled. Inventory is not flat. The bankroll field stays at the starting 10000 while realized PnL is 9.75; `identity_ok()` is what the engine checks, and it holds on both copies.

This is a scripted tape, not the one-hour probe and not a Polymarket recording. The one-hour probe still produced no orders.

## 4. Performance investigation

Compaction stays on the writer thread. A second implementation was not built.

### Locking

`DirLock` takes `flock(LOCK_EX | LOCK_NB)` on `capture.lock` and holds that file until the store is dropped. The lock file is never unlinked. On Linux the lock is per process, so a second file descriptor in the same process fails with `owned by another process`. `Store::compact_directory` takes that lock and is for use after the writer has been dropped. `Store::compact_open` does not take a second lock. It runs `poll_notes` and then `compact::run` on the caller thread, which is the thread that appends the catalog.

### WAL and seal lifecycle

`push` assigns `ingest_seq`, appends the WAL, and acknowledges durability when the WAL fsync policy says so (`wal_sync_every` 16 in the probe's production config). A seal writes the parquet, fsyncs it, writes `.seal.json` by the same temp-file-and-rename path, then advances the watermark. Crash points cover the data write, the seal metadata, the watermark, the catalog append, and WAL compaction. An unsynced WAL tail is outside the recovery point. A checkpoint ahead of both the seal watermark and the WAL refuses to open.

### Catalog publication

`.seal.json` is the byte source of truth for a file. `catalog.jsonl` is the reader index. Compaction writes the output parquet and its seal, fsyncs them, then `publish_replacement` writes `catalog.jsonl.next`, fsyncs it, and renames it onto `catalog.jsonl`. Source paths are removed from that new catalog before the rename. The old source files are unlinked only after the catalog names the output and no longer names the sources. Readers open `catalog.jsonl` only. One read uses one snapshot. If a named file disappears, that attempt is discarded and the catalog is loaded again. Snapshots are not merged.

### Crash recovery if compaction moved off the writer thread

A background thread that called `compact::run` while `push` was appending `catalog.jsonl` would have two publishers. The append and the replacement rename can drop a seal the writer just published, or replace a catalog the compactor just published. The WAL and the seal watermark are also single-writer state. The compaction journal can resume a killed compactor only when it is the only thing updating that directory. Those races are why `compact_open` stays on the writer thread. Moving it requires one catalog publisher and a defined order between seal publication and compaction selection. That change was not started.

### Disk space during compaction

The new parquet exists before the sources are deleted, so free space must hold the output and the sources of the current batch at the same time. A batch takes at most 32 files, each smaller than the 32 MiB target, so the extra space for one batch is bounded by about 1 GB plus the output. Sequential batches do not need a second copy of the whole tree. The safe planning number for one batch is the size of the files being merged plus the new file.

The 1 GB figure is an estimate, not a check. `select` keeps published seals whose `bytes` are below `TARGET_BYTES` (32 MiB) and takes at most `MAX_FILES` (32). The product of those limits is under 1 GB of source bytes. Nothing calls `statvfs` or compares that sum to free space before `seal_rows`.

## 5. Writer thread, this revision

Inspection only. No capture code was changed. Revision `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8` plus the uncommitted V2 files already in the worktree.

On the ingest thread, for every accepted event: dedup lookup, shard choice, WAL append, dedup insert, buffer push, and `ingest_seq` assignment. With `async_seal` (the production config), encoding runs on the sealer thread. The ingest thread still polls seal notes and appends `catalog.jsonl` before it returns to the next event, and it fsyncs the WAL on `wal_sync_every`. With `async_seal` false, `maybe_flush` seals on the ingest thread itself. `checkpoint` and `shutdown` also run on the caller.

Exclusive ownership is the open `Store`. `DirLock::acquire` opens `capture.lock`, calls `flock(LOCK_EX | LOCK_NB)`, writes the pid, and fsyncs. The `File` stays in the store. Dropping the store closes the descriptor, and the kernel releases the lock. The lock file is not unlinked. A second `flock` in the same process fails, including `Store::compact_directory` while that store is open. `compact_open` does not take another lock. It calls `poll_notes` and then `compact::run` on the same thread that appends the catalog.

Catalog append and replacement are serialized only by that single thread. `append_new` opens `catalog.jsonl` with `O_APPEND` and fsyncs the line. `publish_replacement` writes `catalog.jsonl.next`, fsyncs, and renames it over `catalog.jsonl`. There is no mutex inside those functions. A second thread calling `compact::run` during `push` is not the current API. `compact_directory` from another process cannot get the lock while the store is open.

Compaction delays ingestion for the whole `compact_open` call, because the probe invokes it on the ingest thread and `push` does not run during that call. The debug 90-second runs recorded about 2.9 s inside `compact_open` across 6 batches. That number is a debug measurement. It is not a release latency.

When the output write cannot finish, the writer process can stay up. `compact::run` returns the IO error. The journal is already `planned`. Source seals are still named by the old catalog. The next `compact::run` starts at that journal, deletes an output that is not in the catalog, and writes it again. A killed process leaves the same journal. Reopen plus `compact_directory` resumes it. This was observed with a file-size limit, not with a full disk. See section 6.

## 6. Release benchmark

**BLOCKED.**

Writable filesystems on this machine:

| Mount | Type | Device | Size | Free | Use |
|---|---|---|---:|---:|---:|
| `/` | ext4 | `/dev/nvme0n1p5` | 374 GB | 8.3 GB | 98% |
| `/boot/efi` | vfat | `/dev/nvme0n1p1` | 96 MB | 36 MB | 63% |

`/dev/shm` has 16 GB free and is tmpfs. It was not used. `/dev/sda2` is a 466 GB NTFS partition and is not mounted. It was not mounted. `/mnt/pommarket-clob` was not created.

The debug target for this crate is already 3.6 GB. A release profile is a second copy of the arrow and parquet artifacts. The minimum free space before a release run is **20 GB** on one writable disk filesystem: about 8 GB for the release target, 1 GB for one compaction batch sitting beside its sources, and 10 GB left so the measurement is not taken on a volume that is already 98% full. 8.3 GB is below that line, so no release binary was built and no release workload was run.

The workload that will be repeated once a volume qualifies, two runs without compaction and two with it:

```text
cargo build --release --offline --manifest-path prototype/capture-v2/Cargo.toml --bin ingestprobe
probe=prototype/capture-v2/target/release/ingestprobe
"$probe" hour <fresh-dir> 90 16
CAPTURE_V2_COMPACT_EVERY_S=30 "$probe" hour <other-fresh-dir> 90 16
```

`hour` deletes its root at start. Do not point it at `/tmp/capture-v2-hour-gdsm` or `/tmp/gdsm-validation`. Record the final line (`p50_us`, `p95_us`, `p99_us`, `max_us`, `compact_ms`, `sealed_files`, `rejected_backpressure`) and GNU `time -v`. Do not place those release numbers next to the debug 90-second table as if they measured the same binary.

## 7. Compaction when the output cannot be written

**PASS** for a write that fails before the catalog changes. **NOT TESTED** for a filesystem that returns `ENOSPC`. A 12 MB ext4 image was created at `/tmp/capv2-enospc.img`. Mounting it needs root, and `sudo` asked for a password. User namespaces are not permitted here. The stand-in was `RLIMIT_FSIZE` of 20,000 bytes on an isolated copy of a 25-second debug capture (`/tmp/capv2-space-src`, 11 seals, 16,992 events).

Commands, from the repo root, after that capture existed:

```text
cp -a /tmp/capv2-space-src /tmp/capv2-space-eio
python3 -c 'import os,signal,resource; signal.signal(signal.SIGXFSZ, signal.SIG_IGN); resource.setrlimit(resource.RLIMIT_FSIZE,(20000,20000)); os.environ["CAPTURE_V2_COMPACT_TRY"]="/tmp/capv2-space-eio"; os.environ["CAPTURE_V2_COMPACT_OUT"]="/tmp/capv2-space-eio-report.txt"; os.execv("prototype/capture-v2/target/debug/deps/capture_v2-1ce9000199e1ff68", ["capture_v2","--exact","compact::tests::compact_directory_when_requested","--test-threads=1","--nocapture"])'
```

Result: `err ms=495 External: File too large (os error 27)`. Journal stage stayed `planned`. `catalog.jsonl` stayed 11 lines. Source parquet hashes were unchanged. A `.parquet.tmp` for the unfinished output was left on disk. Sources were not unlinked.

Without the limit, the same directory resumed:

```text
ok ms=1241 batches=2 sources=11 outputs=2 rows=16992
```

Comparison with the untouched capture: `left=16992 right=16992 equal=true mismatches=0`, `ingest_seq` 0 through 16,991.

A second copy was killed by `SIGXFSZ` (exit 153) because the signal was left at its default. The journal was `planned`, the partial tmp remained, and the source hashes were unchanged. Resume then produced the same 16,992 events with zero mismatches. `compact_directory` is `DirLock` plus `compact::run`, which is the function `compact_open` calls after `poll_notes`. The open-writer combination, ingest continuing in the same process after the error, was not run.

The unlink of sources happens only after the replacement catalog is in place, so that `EFBIG` failure did not reach a destructive step. The old catalog stayed the reader index. `EFBIG` is not `ENOSPC`. The file-size limit is recorded here as a write-failure observation. It is not coverage of a full filesystem.

## 7.1 Disk-space preflight

Implemented in `prototype/capture-v2/src/compact.rs`. A new batch is checked after `select` and before `write_journal`. That journal write is the first persistent record of the plan. Output parquet, the replacement catalog, and source deletion happen later: `seal_rows` writes `.parquet.tmp` and renames it, stage `published` replaces `catalog.jsonl`, and stage `catalog` unlinks the source seals.

A resume whose journal is already `planned` is checked again before `seal_rows`. Stages `published` and `catalog` are not refused for lack of output space: the output file already exists, and stage `catalog` only unlinks sources.

**Filesystem.** `statvfs` is called on the deepest existing ancestor of the planned output path. The capture root exists, so the call does not create the date or shard directory first. Available bytes are `f_bavail * f_frsize`. On this machine a capture under `/tmp` is ext4 on `/dev/nvme0n1p5`. The call uses the directory it is given, so a root on another mount is checked on that mount.

**Required bytes.**

```text
source_bytes      = sum of the selected seal byte lengths
output_allowance  = source_bytes * OUTPUT_EXPANSION     # OUTPUT_EXPANSION = 2
required          = source_bytes + output_allowance + SPACE_MARGIN_BYTES
SPACE_MARGIN_BYTES = 64 MiB
```

`source_bytes` counts the seals that stay on disk until the catalog names the replacement. `output_allowance` is the merged parquet. The temp file is renamed onto that parquet, so the two do not exist together and are not both added. The 64 MiB margin covers the seal JSON, `catalog.jsonl.next`, the journal, and block rounding.

`select` already limits a batch to `max_files` seals, each with `bytes < target_bytes`. When `max_files * (target_bytes - 1)` fits in `u64`, that product is the ceiling on `source_bytes`. Production defaults are 32 files and 32 MiB, so that ceiling is just under 1 GiB of source bytes and `required` is just under 3 GiB plus 64 MiB. Tests that set `target_bytes` to `u64::MAX` have no byte cap; the check uses the selected sum, and the product is not computed. The old 1 GB estimate is not the check.

**Typed errors.** Not enough free space returns `CompactError::InsufficientSpace`. `Store::compact_open` and `Store::compact_directory` surface that as `Error::InsufficientSpace` with the same text: path, available, required, source bytes, output allowance, expansion, and margin. The text says whether a journal was written. A `statvfs` failure returns `CompactError::Stat` and, through the store, `Error::Io`. Neither path writes a new journal, changes `catalog.jsonl`, or deletes a source seal. Ingest after a refusal still accepts a later event.

**`statvfs` does not reserve space.** Another writer can fill the filesystem after the check. A write error after a successful preflight leaves the journal at `planned`, leaves the previous catalog in place, and leaves the source seals in place. The next `run` sees that journal, deletes only an output the catalog does not name, checks free space again, and retries. The preflight does not eliminate `ENOSPC`.

**Tests.** `cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop` — lib 91 passed, `forced_stop` 2 passed. The six preflight cases:

| Case | Result |
|---|---|
| Live `statvfs`, four small seals | **PASS** — compaction finished and event ids matched |
| Available bytes forced to 1024 | **PASS** — `InsufficientSpace`, no `compact.journal`, catalog bytes and source paths unchanged |
| Output write forced to fail after the preflight | **PASS** — journal stayed `planned`, catalog and sources unchanged, a `.parquet.tmp` was left; the next `run_with` completed and event ids matched |
| Same directory after that failure, with the failure cleared | **PASS** — covered by the resume above |
| `statvfs` forced to return an error | **PASS** — `CompactError::Stat` names the error, no journal, catalog unchanged |
| Open store, `compact_open` refused, then another `push` | **PASS** — the new event was durable and the five ids loaded |

The six rows above are injected. They are not a real `ENOSPC` result. The filesystem run is section 7.2.

## 7.2 Real Filesystem ENOSPC & Recovery Validation

**PASS.** Compaction was given a filesystem that still had enough free space for the preflight. After `compact.journal` was renamed into place, a second writer filled that filesystem. The output `write` then returned `ENOSPC`. The old catalog and the four source seals stayed. After space was freed inside that filesystem only, the same journal completed, the original event ids were present once, and a later ingest was durable.

This is a different result from the injected output-write failure in section 7.1 and from an `InsufficientSpace` refusal. The preflight passed. `sudo` and user namespaces still cannot mount a loop device here. `udisksctl loop-setup` can. The older 12 MB image at `/tmp/capv2-enospc.img` was left unused: it is smaller than the 64 MiB margin, so a compaction there would be a preflight refusal.

**Filesystem.** A new image, `/tmp/capv2-enospc-real.img`, formatted `ext4`, label `capv2-enospc`, UUID `e19e74c5-2406-45b8-acda-08222a416cce`, reserved block count 0, 4096-byte blocks. It was grown to 262144 blocks (1 GiB) before the failing run. `udisksctl` attached it as `/dev/loop5` and mounted it at `/media/yuri/capv2-enospc` with `rw,nosuid,nodev,relatime`. The filesystem root inode was set to uid 1000 so this user could write. The host root was not filled. A first 384 MiB size was too small for the 64 MiB margin once the seals existed, so the image was grown. That is a fixture change. The compaction code was not changed to make the write fail.

**Dataset.** Four seals on shard 00, date 2023-11-14, parts 1–4. Each parquet is about 10,007,401 to 10,007,971 bytes, under the 32 MiB `select` limit. `source_bytes = 40,027,899`. `required = 187,192,561` (`source_bytes * 3 + 64 MiB`). Free space before compaction was `f_bavail * f_frsize = 931,885,056` (227,511 blocks). The preflight had 744,692,495 bytes of room.

**Exhaustion.** `inotify` reported the rename to `compact.journal`. `posix_fallocate` then created `/media/yuri/capv2-enospc/FILLER` of 931,876,864 bytes in 0.0005 s. `statvfs` after that reported `f_bavail = 0` and `f_bfree = 4096`. Usable space for this user was 0. The reserved-block count stayed 0; the 4096 blocks in `f_bfree` were not allocatable by the compaction process.

**Errno and failure point.** The process printed `COMPACT_ERR External: No space left on device (os error 28)`. `strace` showed the sequence: `rename(.../compact.writing, .../compact.journal) = 0`, then `openat(.../part-000005.parquet.tmp, O_WRONLY|O_CREAT|O_TRUNC) = 3`, then `write(3, "PAR1...", 1551) = -1 ENOSPC`. The same `write` was retried once and returned `ENOSPC` again. No successful compaction was reported.

**State after the error.** The process had exited. The journal was still `planned` and named parts 1–4 as sources and `part-000005.parquet` as the output. `catalog.jsonl` was unchanged: 780 bytes, sha256 `15b678ca36c5b837e93400cd963d28be4de90cb9cc19bca6e75fc6dc7eb0d896`, four source paths, and no part 5. The four source parquet files and their `.seal.json` files had the same sizes and sha256 as before the run. `part-000005.parquet` did not exist. `part-000005.parquet.tmp` existed and was 0 bytes, so it was not a published seal. While `f_bavail` was still 0, `load_events` returned `e0` seq 0, `e1` seq 1, `e2` seq 2, `e3` seq 3: count 4, unique 4, duplicates 0, monotonic.

**Recovery.** Only `FILLER` was deleted. Free space returned to 931,880,960 bytes. The source seals were not rewritten. A restart was killed with `SIGKILL` (exit -9) after `part-000005.parquet.tmp` had grown to 16,002,660 bytes and before `part-000005.parquet` existed. The journal stayed `planned`, the catalog hash stayed `15b678ca36c5b837e93400cd963d28be4de90cb9cc19bca6e75fc6dc7eb0d896`, and the four sources were still present. The next `compact` printed `COMPACT_OK batches=1 sources=4 outputs=1 rows=4` and `JOURNAL absent`. `load_events` then returned the same four ids once, in seq 0 through 3, and the catalog named only `part-000005.parquet`. A further `push` of `e-after` survived shutdown and reload as seq 4. The five ids were unique and monotonic. The catalog then also named `part-000006.parquet`.

**Regression.** `cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop -- --test-threads=8`: lib 94 passed, 0 failed; `forced_stop` 2 passed, 0 failed. The env-gated driver `enospc_driver_when_requested` returns immediately unless `CAPTURE_V2_ENOSPC_ROOT` is set, so this suite did not touch the image.

**Cleanup.** `udisksctl unmount -b /dev/loop5` succeeded. `/tmp/capv2-enospc-real.img` was removed. `findmnt` no longer shows `/media/yuri/capv2-enospc`. `udisksctl loop-delete` times out on the already-cleared device; `/dev/loop5` has size 0 and no backing file. The host root had 7,487,168,512 bytes free before the image was created and 7,884,955,648 bytes free after the image was deleted.

| Check | Result |
|---|---|
| Injected write failure (section 7.1) | separate from this run |
| Preflight `InsufficientSpace` | did not happen; 744,692,495 bytes of room |
| Real `ENOSPC` after the journal | **PASS** — errno 28 on the parquet `write` |
| Catalog and source seals preserved | **PASS** |
| Incomplete output unpublished | **PASS** — 0-byte `.parquet.tmp`, absent from the catalog |
| Recovery without reseeding | **PASS** |
| `SIGKILL` during that recovery, then a second restart | **PASS** |
| Event ids exactly once | **PASS** — `e0`–`e3`, then `e-after` seq 4 |
| Ingest after recovery | **PASS** |
| Regression | **PASS** — 94 and 2 |
| Image unmounted and deleted | **PASS** |

## 8. Paired-capture plan

Not started. The V1 tree at `/tmp/gdsm-validation/archive` stays read-only. It is not converted.

1. **Universe.** Read condition and token ids from the V1 directory names under `dataset=l2_capture` (14 conditions, two tokens each, dates 2026-11-30 through 2026-12-05). Give that exact id list to a new V2 writer. Do not read the parquet bodies to synthesize V2 rows.
2. **Storage.** A new directory on a filesystem with at least 20 GB free, outside `/tmp/gdsm-validation` and outside `/mnt/pommarket-clob`. V2 writes only there. V1 capture, if it runs at all, writes only to its own new directory. The validation copy is not a writer target.
3. **Clock.** Both writers must be fed by the same live session, or by one replay source that is neither of the two outputs. Record `timestamp_received` in each writer's own clock and keep the exchange timestamp the venue sent. Alignment is join on `(condition_id, token_id, exchange_ts, event_type, payload hash)`, then a second pass ordered by receive time inside each writer. `ingest_seq` is compared for gaps inside one writer. It is not expected to match across writers.
4. **Diff.** Sort each side by `(exchange_ts, receive_ts, event identity)`. Report missing ids, duplicate ids, order disagreements, and field diffs for price, size, side, and book levels. Known spelling differences must be listed before the run and applied by an explicit map. Anything else is a mismatch line in a JSON report. Empty mismatch count is the only pass.
5. **Failures.** Each writer logs start, stop, crash, and restart with pid and UTC time to its own file. A restart does not delete the other writer's files or the validation archive. The comparison includes a gap row wherever either side's sequence or receive time jumps across a recorded restart.
6. **Volume.** At least one continuous hour, and at least one million accepted events on each side, covering every selected token at least once. Shorter than that, the previous synthetic hour is the better description of the result.
7. **Authorization.** A separate explicit request, plus the storage target from step 2. This task does not start either writer.

## 9. Acceptance for a default-source change

All of the following, on a revision that still has V2 off by default:

| Gate | State |
|---|---|
| Paired V1/V2 capture of the same markets and interval, with the diff from section 8 | **BLOCKED** on storage and a separate authorization |
| Release ingest, with and without `compact_open`, on a filesystem with ≥ 20 GB free | **BLOCKED** |
| Free-space refusal before compaction writes, or a reviewed decision that the current journal resume is enough | **PASS** — preflight in section 7.1, and real `ENOSPC` recovery in section 7.2. The preflight still does not reserve space |
| Compaction stays on the writer thread until a single catalog publisher exists | **held** — not changed here |
| Migration `0071` applied only by the normal migration path after the above | **not applied** |

Until the paired capture and the release measurement are both PASS, V2 stays off the default path.

## 10. Final End-to-End Integration & Production Readiness Audit

Date: 2026-12-08. Local only. V2 was not enabled. Migration `0071` was not applied. No production path was mounted or written. No bot was created. Nothing was committed or pushed.

**Overall: not ready to enable.** Isolated capture, seal, catalog, compaction, and the scripted GDSM replay path passed the tests below. The operational retention rule (30 active markets, about one month, HDD) is not implemented in this crate. A bounded replay window that matches no seal returns success and zero events.

### 1. Repository

Branch `feature/gdsm-adaptive-unpaired`. HEAD `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8`. The working tree is dirty (26 modified paths, 18 untracked). Those edits were left in place. This pass added tests in `prototype/capture-v2/src/compact.rs` only. It did not change compaction, sequence, catalog, or retention rules.

### 2. Components exercised

| Component | Where | This pass |
|---|---|---|
| `Store` WAL, sequence, seal, reopen | `prototype/capture-v2/src/store.rs` | executed by the library and `forced_stop` tests |
| Catalog replace and `read_range` | `prototype/capture-v2/src/catalog.rs` | executed |
| Compaction journal `planned` → `published` → `catalog` | `prototype/capture-v2/src/compact.rs` | executed, including process exit at each fault stage |
| Disk preflight | `require_space` / `statvfs` | executed by the six injected tests. Real `ENOSPC` was not repeated; section 7.2 stands |
| `retention::plan` | `prototype/capture-v2/src/retention.rs` | the function test ran. Nothing in the crate calls `plan` |
| GDSM via `run_gdsm_v2` | `backend/src/historical_backtest/v2_source.rs` | eight `v2_source` tests ran |

### 3. Environment

Host root is ext4 on `/dev/nvme0n1p5`, about 7.9 GB free. `/mnt/pommarket-clob` is absent. Tests used temp directories on that root. The 1 GiB ENOSPC image from section 7.2 is already gone and was not recreated.

### 4–8. Capture, WAL, seal, catalog, compaction

| Requirement | Result | Evidence |
|---|---|---|
| Ingest and durable ack | **PASS** | `the_first_event_in_an_empty_store_is_sequence_zero_and_durable`, `unsynced_push_is_not_a_durable_ack_and_sync_makes_it_one` |
| WAL and sequence recovery | **PASS** | `unsynced_wal_tail_is_outside_the_recovery_point`, `an_abrupt_exit_after_a_durable_ack_is_recovered_with_the_later_sequence`, `several_events_before_compaction_keep_increasing_sequences`, `compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark` |
| Seal survives the 16 crash points | **PASS** | `every_crash_point_reopens_without_losing_the_event` exits the process at each point and reopens one event |
| Process kill after a durable ack | **PASS** | `forced_stop`: `kill_minus_nine_keeps_only_events_acked_by_sync_durable`, `process_exit_with_a_pending_dedup_batch_recovers_from_the_wal_once` |
| Catalog stays the reader index | **PASS** | hash mismatch and missing parquet refuse open; a retired snapshot is retried; unpublished files are ignored |
| `max_files` | **PASS** | six seals with `max_files = 2` took more than one batch; ids `e0`–`e5` once |
| `target_bytes` | **PASS** | `target_bytes = 1` selected nothing, wrote no journal, and left the catalog bytes unchanged |
| Ordering and id uniqueness after compact | **PASS** | `compaction_keeps_every_event_and_a_second_pass_is_idle` and the interrupt-stage tests |
| Journal stages | **PASS** | `an_interrupted_compaction_resumes_without_losing_events` kills the process at `before_output`, `during_output`, `after_publish_before_catalog`, and `after_catalog_before_retire`. Resume returns `e0`–`e3` |
| Source delete only after the new catalog | **PASS** | same four stages, plus the open-file tests |
| Real `ENOSPC` | **PASS** by section 7.2 | not repeated this pass |

`during_output` exits before `seal_rows`. The mid-write `ENOSPC` case is the section 7.2 `write` of the `PAR1` header, not that fault name.

### 9. Crash matrix

| Interruption | How | Persistent state and recovery | Ids | Result |
|---|---|---|---|---|
| During ingestion | Push without the durable sync | Unsynced tail is outside the recovery point; a later sync is durable | the acked id only | **PASS** |
| After WAL fsync | `SIGKILL` and process exit in `forced_stop` | Reopen keeps acked events | acked ids only | **PASS** |
| During shard sealing | `process::exit` at `before_data_write`, `during_data_write`, `after_data_sync`, `after_data_rename`, `before_seal_meta`, `during_seal_meta`, `after_seal_meta_sync` | Reopen seals the event; temp junk is not the record | `kept` once | **PASS** |
| After seal creation | same test at `before_watermark`, `after_watermark`, and the four catalog points, plus `before_wal_compact`, `during_wal_compact`, `after_wal_compact` | Reopen finds one published event | `kept` once | **PASS** |
| After compaction journal | exit at `before_output` | Journal remains; resume compacts | `e0`–`e3` once | **PASS** |
| During Parquet output | section 7.2 `write` returned errno 28; injected failure leaves a temp file | Catalog unchanged; resume after space or after clearing the injected failure | original ids once | **PASS** |
| After output, before catalog | exit at `after_publish_before_catalog` | Output exists, sources remain, resume publishes once | `e0`–`e3` once | **PASS** |
| During catalog publication | exit at `after_catalog_before_retire` and the catalog crash points | Old or new catalog is readable; resume does not duplicate | one copy | **PASS** |
| After catalog publication | stage `catalog` unlinks sources; an already-open fd still reads the old bytes | New catalog is authoritative | ids match | **PASS** |
| During retention cleanup | no V2 process deletes by age or watchlist | nothing to interrupt | — | **NOT TESTED** |

### 10. Retention and storage

`retention::plan` deletes only sealed, unprotected paths, oldest path first, until `max_bytes` is met. `an_active_replay_file_is_not_deleted_even_when_over_budget` passed. No store, worker, or replay path calls `plan`. There is no age field, no market count, and no watchlist remove/re-add.

| Requirement | Result |
|---|---|
| Byte-budget planner keeps a protected file | **PASS** (function test only) |
| Exactly 30 active capture markets | **FAIL** — V2 has no market-count limit |
| About one month retained per market | **FAIL** — V2 has no retention age |
| Cap enforced on a live capture directory | **NOT TESTED** — the planner is not called |
| Removed market, then re-added | **NOT TESTED** |
| Cleanup killed mid-delete | **NOT TESTED** |
| No delete of a catalogued seal or an active replay file on disk | **NOT TESTED** end to end. The planner test refuses a `protected` flag and an unsealed temp file |

### 11. HDD

**BLOCKED.** `/mnt/pommarket-clob` is not mounted. Capture in this pass was on the NVMe root. V2 has no path that places the archive on an HDD.

### 12–14. GDSM replay

`run_gdsm_v2` reads `catalog.jsonl` through `read_range`, maps events with `ingest_seq` as the replay ordinal, and calls `run_gdsm`. A missing catalog returns an error and does not read another layout. `v2_does_not_fall_back_to_l2_capture` passed.

| Check | Result |
|---|---|
| Scripted tape, two uncompacted runs and one compacted run, same `HistoricalReport` | **PASS** — `scripted_trades_match_after_compaction`. The test requires a YES buy, a later NO buy, at least one partial fill, a filled sell, and a non-zero inventory. Thresholds were not changed |
| Compacted and uncompacted catalogs through `gdsm::step` | **PASS** — `compacted_and_uncompacted_v2_tapes_match_through_gdsm_step` |
| Book with no levels | **PASS** — rejected before `gdsm::step` |
| One-hour tapes | **NOT TESTED** this pass. `hour_tapes_gdsm_when_requested` returns immediately unless its env vars are set |
| Full-tape `ingest_seq` hole | **NOT TESTED** as a fixture. With `contiguous: true`, `read_range` returns `missing ingest sequence ...` |
| Window with no overlapping seal | **FAIL** for the explicit-missing rule. `a_window_with_no_seal_returns_no_events_and_no_error` got `Ok` with zero events and zero seals. `run_gdsm_v2` sets `contiguous: false` whenever `from_ms` or `to_ms` is set, so that window is also not checked for a sequence hole |
| Per-decision source and coverage | **NOT TESTED**. `V2Replay` carries `source`, root, bounds, `events_loaded`, and `seals_read` for the whole run. This pass did not assert a per-decision coverage record |

### 15. Failure visibility

| Failure | Result |
|---|---|
| Insufficient space | **PASS** — `Error::InsufficientSpace`, no new journal |
| `statvfs` error | **PASS** — `CompactError::Stat`, no new journal |
| WAL write `ENOSPC` | **NOT TESTED** |
| Parquet write error | **PASS** — injected and, in section 7.2, errno 28 |
| Catalog publish crash | **PASS** — crash points above |
| Corrupt or missing seal | **PASS** — open refuses |
| Retention cleanup error | **NOT TESTED** |
| Restart loop with no diagnostic | **NOT TESTED**. Compaction returns the error to the caller; it does not restart itself |

A bounded empty window is the case that succeeds without a diagnostic.

### 16. Regression commands

```text
cargo test --offline --manifest-path prototype/capture-v2/Cargo.toml --lib --test forced_stop --bin ingestprobe -- --test-threads=8
```

Lib 97 passed, 0 failed. `ingestprobe` 1 passed. `forced_stop` 2 passed. Env-gated tests with no env (`enospc_driver_when_requested`, `hour` equivalent, bench, compare) returned without touching an external dataset.

```text
CARGO_TARGET_DIR=/tmp/pom-backend-v2-target cargo test --offline --manifest-path backend/Cargo.toml --lib historical_backtest::v2_source -- --test-threads=4
```

8 passed, 0 failed, 749 filtered out.

### 17. Remaining blockers

1. V2 does not enforce 30 active markets or a one-month retention age, and it does not delete from a capture directory.
2. A replay window with no seal is an empty success.
3. Capture on the HDD is blocked: the mount is absent, and the crate has no such placement.
4. Release ingest on a filesystem with at least 20 GB free remains blocked.
5. `statvfs` still does not reserve space. Section 7.2 shows a later `ENOSPC` is recoverable.
6. The one-hour GDSM tape was not replayed again in this pass.

### 18. Readiness

Do not enable V2 and do not apply migration `0071`. The isolated writer recovers across the seal and compaction points that were executed. That is not a production storage policy, and a ranged replay can report an empty tape where the window simply missed every seal.

