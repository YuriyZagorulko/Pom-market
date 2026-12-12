# Historical Capture V2 — Integration Review

Audit only. No source files were modified, no migration was applied, and no commit or push was made. The only file added by this review is this report.

## 1. Executive summary

The bounded-memory hour showed that one long-lived process can seal continuously, keep payload memory and the WAL small, and hold a stable latency tail. That run did not restart the store.

A restart after the WAL has been compacted assigns new events `ingest_seq` 0 again. Recovery then treats those events as already sealed and drops them. This was demonstrated in an isolated `/tmp` directory: an event with `PushOutcome.durable == true` was absent after reopen, while its WAL bytes were still on disk. Until that is fixed and covered by a regression test, V2 must not be integrated into the worker or pointed at a capture directory that will be reopened.

V2 replay is also not on the backtest execution path. `load_v2` is called only from its own unit test. `preflight` treats `V2Only` as “do not require L2”, then the rest of the backtest still uses the V1 catalog. Selecting V2 does not read `catalog.jsonl`.

The file engine does not use `0071_capture_v2_catalog.sql`. The migration is additive and unapplied. Applying it would not fix the sequence bug and would create a second catalog the writer does not update.

## 2. Repository state

| Item | Value |
| --- | --- |
| Branch | `feature/gdsm-passive-accumulation` |
| HEAD | `f22e206f2ff17a7dc095adc1a1a8c7fe8aa638e8` |
| `main` | `82aa90009dd84bffacbbab9666d894504a6752bb` |
| `origin/main` | `82aa90009dd84bffacbbab9666d894504a6752bb` |
| Staged diff | empty |
| HEAD relative to `main` | identical commit; all work is uncommitted |

The branch name changed during the earlier diagnostic session. HEAD did not move. This review did not switch branches.

## 3. Change ownership

### Historical Capture V2

- Untracked `prototype/` (the capture-v2 crate, tools, and tests).
- Untracked `backend/src/historical_backtest/v2_source.rs`.
- Untracked `backend/migrations/0071_capture_v2_catalog.sql`.
- Untracked `docs/qa/HISTORICAL-CAPTURE-V2-BOUNDED-MEMORY-AND-SEALING-REPORT.md`.
- Unstaged `backend/Cargo.toml` and `backend/Cargo.lock`: path dependency `capture-v2 = { path = "../prototype/capture-v2" }`.
- Unstaged `backend/src/historical_backtest/mod.rs`: `mod v2_source`.
- Unstaged `backend/src/historical_backtest/execute.rs`: `preflight` calls `v2_source::classify` and skips the L2 requirement for `V2Only`.
- Unstaged Dockerfiles and `docker-compose.dev.yml`: copy or mount `prototype/capture-v2` so that path dependency builds. They do not start a V2 collector.

### GDSM

Unstaged and not part of V2: `backend/src/gdsm/**` (engine, analytics, feasibility, inventory, selection, store), `.cursor/skills/gdsm/SKILL.md`, and `docs/qa/GDSM-1-HOUR-PRODUCTION-SUPERVISED-RUN-REPORT.md`. `backend/src/historical_backtest/audit.rs` changes a GDSM fill test (`a_touch_fills_only_the_size_beyond_the_displayed_bid`). It does not reference V2.

### Worker

`backend/src/bin/worker.rs` calls `gdsm::recover_orphaned_selection_scans` on startup. It does not open a V2 store or read `catalog.jsonl`.

### Shared infrastructure

`backend/Cargo.toml`, `Cargo.lock`, three backend Dockerfiles, and `docker-compose.dev.yml` exist so the backend crate can compile the new path dependency. That couples the production image build to the prototype tree. It does not switch capture or replay to V2.

### Unknown

`.cursor/skills/historical-data-recording/SKILL.md` has a small unstaged edit. This review did not treat it as V2 behavior.

### Dependencies between groups

GDSM paper trading does not read the V2 store. The worker’s new scan recovery does not call V2. The only compile-time edge is `pommarket` → `capture-v2` via the path dependency, plus `preflight`’s classify call. Runtime capture is still V1 (`pom-clob-capture` / `l2_capture`). A GDSM backtest that passes `V2_ONLY` changes the preflight error list and then still resolves markets through the V1 catalog.

## 4. Architecture and durability

Actual path in `prototype/capture-v2/src/store.rs`:

`push → dedup check → limit check → WAL append → optional fsync → dedup note → shard buffer → seal thread → parquet + .seal.json → in-memory watermark → catalog.jsonl append → WAL compact when over 256 KiB, on checkpoint, or on shutdown`

| Stage | Authoritative state | Recovery |
| --- | --- | --- |
| Accepted, not fsynced | Bytes in the WAL `BufWriter` only | Open truncates the file to `wal.durable`. Those bytes are discarded. `PushOutcome.durable` is false. |
| WAL durable | `ingest.wal` prefix named by `wal.durable` | `Wal::open` keeps that prefix. `recover` replays records whose `ingest_seq` is greater than that shard’s watermark. |
| Dedup | `dedup/log` complete `V1` frames, cached as 16-byte keys | Rebuilt from the log on open. A torn frame is ignored. The bloom is not consulted by `contains`. Pending ids live only in the WAL until flush. |
| Sealed | `.seal.json` whose sha256 and size match the parquet | `load_seals` sets `sealed_through[shard]` to `wal_seq_end`. A seal whose parquet is missing is skipped and does not move the watermark. |
| Catalog | `catalog.jsonl`, rebuilt from `.seal.json` by `reconcile` on open | Readers use the log only. Duplicate sha256 lines collapse. A torn JSON line is skipped. |
| Watermark | In memory, derived from seal files. `wal.ckpt` stores `committed_seq` but compact does not use it to drop rows | Recomputed by `load_seals`. Not a separate source of truth. |
| Compaction | Rewritten `ingest.wal` plus `wal.durable.next` then `wal.durable` | A row is omitted only when `ingest_seq <= sealed_through[shard_of(token)]`. |

`PushOutcome.durable` is the return value of `Wal::append`: true when that append crossed `wal_sync_every`, the age limit, or `wal_sync_every == 0`. It is not seal, catalog, or replay visibility. `sync_durable` fsyncs the WAL and the dedup batch. Trade-cursor comments say cursors move only after that; no production caller does so today.

Ingest sequence is `wal.next_seq`, incremented in `push`. On open it is set from the last record still in the durable WAL, or 0 when that prefix is empty (`Wal::open`). It is not raised to the seal watermarks or to `wal.ckpt`.

Shard ownership is `shard_of(token_id or event_id)`, FNV-1a modulo `shards`. The seal thread owns parquet creation. The ingest thread owns the WAL, the watermark vector, and catalog append (`record_async_seal`). There is one sealer thread, not one thread per shard.

An event can be acknowledged durable and then become permanently unavailable to replay. See finding C1. The one-hour process did not hit this because it never reopened the store.

## 5. Crash consistency matrix

“Demonstrated” means this review ran it, or a named existing test covers that transition. “Code” means the conclusion follows from reading the functions and was not re-executed here. Prior forced-stop and crash-point tests were not re-run in this audit.

| # | Transition | Survives | Replayed | Duplicated | Lost | Automatic | Evidence |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | Before WAL write (`Backpressure`, `Duplicate`, `DiskFull`) | Nothing for that event | No | No | The event was refused, not acknowledged | Caller must retry | Code, `push` |
| 2 | During WAL write, before flush | Prior `wal.durable` prefix | Yes, that prefix | No | The partial record is outside the prefix if it never reached `sync` | Open truncates to `wal.durable` | Code, `Wal::open`. Prior kill-9 test covered the unsynced tail; not re-run |
| 3 | After write, before fsync | Same as 2. `durable == false` | No for that event | No | That event, by contract | Yes | Code. Prior `unsynced_push` test; not re-run |
| 4 | After WAL fsync, before the shard buffer holds it | WAL prefix | Yes, if `ingest_seq` is above the watermark | No | See C1 if the sequence was reused | Only when the sequence is above the watermark | **Demonstrated** for the reuse case |
| 5 | During shard append (buffer or seal channel) | WAL, if fsynced | Same as 4 | No | In-memory copy only | Yes, from WAL, subject to C1 | Code |
| 6 | During shard flush / parquet temp | WAL. Temp parquet is deleted by `discard_tmp` | Unsealed WAL rows | No | The temp file | Yes | Code, `discard_tmp`. Prior missing-seal test; not re-run |
| 7 | During `.seal.json` write | Parquet may exist without a valid seal | WAL rows if not compacted and sequence is above the watermark | A later seal can rewrite the same `part_no` | A parquet with no seal is invisible to replay | Yes, if the WAL row remains | Code. Prior crash-point test `during_seal_meta`; not re-run |
| 8 | Seal fsynced, catalog not yet appended | `.seal.json` and parquet | Not from WAL if the watermark covers the seq | No, if reconcile runs | Invisible to `load_events` until reconcile | `reconcile` on next `open` | Code, `catalog::reconcile`. Prior crash points `before_catalog` / `during_catalog`; not re-run |
| 9 | During catalog append | Seal files. A torn last line is skipped by `load` | No | A retried line with the same sha256 is collapsed | No, if the seal file remains | Yes, reconcile | Code |
| 10 | Catalog durable, watermark only in memory | Catalog and seal files | `load_seals` rebuilds the watermark from seal files | No | No, for events in those seals | Yes | Code. The watermark is not a separate file |
| 11 | Watermark set, before compaction | Full WAL plus seals | Recovery skips covered seqs and reads seals | No | No | Yes | Code, `recover` |
| 12 | During compaction | `wal.durable.next` names the new length; rename publishes the new WAL | Rows with seq above the watermark | No | Rows with seq at or below the watermark, including reused sequences | Open adopts `wal.durable.next` when lengths match | Code. Prior `after_wal_compact` child exit; not re-run. C1 demonstrated separately |
| 13 | Restart | Seal files, catalog, durable WAL prefix | Unsealed rows whose seq is above the watermark, then `seal_all` | Same `event_id` in the WAL is inserted once per open | Durable rows whose seq is at or below the watermark, and anything never fsynced | Yes for the seq-above-watermark case | **Demonstrated** that a fsynced seq-0 row after a prior seal is not recovered |

Manual intervention is not required for the cases recovery handles. It cannot bring back an event C1 has skipped. There is no operator repair short of still having the pre-compaction WAL, which compaction deletes.

## 6. Catalog and shard integrity

`catalog.jsonl` has no version field. Each line is a JSON object with `path`, `sha256`, `rows`, `bytes`, `shard`, `wal_seq_end`. `.seal.json` carries `schema_version` (`capture-v2.2` in the writer). The reader does not check that version.

Publication is an append plus `sync_all` on the catalog file. It is not a rename of a new catalog. Directory fsync runs only when the file is created. A power loss before the directory entry for a brand-new catalog is durable is a filesystem question; this review did not simulate power loss (UNVERIFIED).

Shard paths are `capture_v2/date={date}/shard={shard}/part-{part_no}.parquet`. `part_no` comes from the in-memory counter restored as the max `part_no` in seal files. Two processes can pick the same `part_no`.

| Reader state | `load_events` behavior | Recoverable from seals? |
| --- | --- | --- |
| Catalog valid, files present | Reads each sha256 once, sorts by receive time, `ingest_seq`, `event_id` | Yes |
| Catalog missing | Error, will not walk parquet and will not fall back to V1 | `reconcile` can rebuild it. Replay does not call `reconcile` | 
| Torn last line | That line is skipped. Earlier lines remain | Yes, reconcile fills a missing sha |
| Valid line whose parquet is gone | Error `published shard is missing` | Not from the catalog. Only if the WAL row was not compacted |
| Sealed parquet with no catalog line and no process restart | Invisible | The next `Store::open` reconciles. A replay-only tool does not |
| Orphan parquet without `.seal.json` | Ignored | Ignored. Prior test; not re-run |
| Seal hash mismatch | `load_seals` returns an error and open fails | Operator must remove or repair the file. No automatic quarantine |

Replay-only use of `catalog.jsonl` is safe when every line’s file exists and sha256 collisions are absent. It is not a full recovery tool. A missing catalog is an error even when every `.seal.json` is intact. That is recoverable by opening the store, not by calling `load_v2`.

## 7. Memory and performance

Sources: `/tmp/capture-v2-bench-bounded/summary.json`, `/tmp/capture-v2-hour-final/metrics.jsonl` (60 lines, left in place). The earlier hours under `/tmp/capture-v2-hour-bounded` and `/tmp/capture-v2-hour-flat` are the runs where p99 climbed to 524,288 µs. They were not modified.

Final hour, one process, no restart, debug build:

| Metric | Observed |
| --- | --- |
| Accepted at t=3600 | 1,267,239 |
| Sealed rows at t=3600 | 1,266,071 |
| Seal files after shutdown | 2,751 |
| WAL peak | 1,562,013 bytes; 0 after shutdown |
| Unsealed payload peak | 281,330 bytes |
| Oldest unsealed peak | 4,997 ms |
| RSS | 83.5 MB at t=60, 91.9 MB at t=120, 93.2 MB from t=2460 through t=3600 |
| VmHWM | 93,228 KiB |
| p99 bucket | 8,192 µs at t=60, then 16,384 µs from t=660 through t=3600 |
| Backpressure | 0 |

Payload counters stayed bounded in that process. RSS flattened after the 2^21-slot id table’s pages were touched. This does not measure a second hour, a restart, or a multi-day catalog.

Hot-path costs that are bounded per event after the fixes: dedup `contains` is a hash of a 16-byte key; catalog append does not reread the file; compaction rewrites a WAL that is kept near 1 MB.

Costs that grow with history, on open or over retention, not on each of the hour’s events:

- `load_seals` walks every `.seal.json` and hashes the whole parquet (`hash_file`).
- `catalog::reconcile` walks the same tree and `load`s the whole catalog.
- `catalog::load_events` reads every published parquet into a `Vec` and sorts it.
- File count. This hour produced 2,751 files. At that rate a day is on the order of 66,000 files and a month on the order of 2 million. That extrapolation is not a measured retention run. It is enough to treat directory size as an integration issue: `open` is O(files + sealed bytes), and inode use is linear in wall time because the 5 s age fires before the 2,048-row trigger at this event rate.
- `DURABLE_SLOTS` is 2^21. This hour inserted about 1.27 million ids. A second similar hour exceeds the table and hashbrown resizes. RSS is then no longer the flat 93 MB.

No per-event O(n²) scan remains on the path that the final hour executed. `reconcile` plus a full catalog reload is O(files) per open. `publish` (the scanning helper) is not used on the ingest hot path; `append_new` is.

Do not treat 350 events/s or 93 MB RSS as a production capacity. The run was one debug process, synthetic 200-byte events, and no restart.

## 8. Backpressure and failures

`enforce_limits` runs after a non-blocking flush attempt and before `Wal::append`. Over the unsealed byte cap or, after one compact attempt, over `wal_max_bytes` (32 MiB in production), `push` returns `Error::Backpressure` and does not acknowledge the event. The hour never hit those caps. The earlier `pressure` probe and `unsealed_byte_limit_backpressures_then_resumes` did. Those tests were not re-run here.

| Condition | Behavior | Gap |
| --- | --- | --- |
| Queue full | `try_send` returns the rows to the ingest buffer; a later push returns `Backpressure` | Test exists; not re-run |
| Sealer held | Ingest does not take the gate lock | Demonstrated previously; the sequence demo also held the gate |
| Sealer I/O error | Batch is put back; watermark does not advance; WAL still has the row if the sequence is valid | Failed-seal test exists; not re-run. C1 still drops the row if the sequence was reused |
| `fail_shard` / `DiskFull` | Returned before the WAL append | Test hook, not a real ENOSPC injection |
| Permission or other I/O | `Error::Io`. A fsync failure after `write` can leave `durable == false` or surface on `sync` | No automated ENOSPC or EACCES run (UNVERIFIED) |
| Short or corrupt WAL frame | `decode_wal` stops at a short length. `durable_records` errors if the file is shorter than `wal.durable` | Short tail is code. A bit flip inside a valid-length JSON record returns `Error::Io` and open fails. No fuzz test |
| Shutdown under pressure | `shutdown` sends `Finish` and waits for the sealer | `Drop` sets the stop flag and does not send `Finish`, so an unsealed batch is abandoned. Recovery depends on the WAL and on C1 |
| Upstream | Nothing in `backend/` calls `Store::push` | Refusal cannot propagate to a collector that does not exist yet |

Accepted durable events are not recoverable under every failure. C1 is the counterexample. Disk-full behavior of a real filesystem is UNVERIFIED.

## 9. Concurrency and lifecycle

`Store::push` takes `&mut self`. The sealer communicates by channels. The ingest thread does not hold the optional test gate while the sealer needs it. That is in-process only.

There is no `flock`, lock file, or pid file on the capture directory. Two processes can append to the same `ingest.wal`, write the same `part_no`, and append to the same catalog. In-process mutexes do not prevent that. No test opens the directory twice. This is a code finding, not a demonstrated corruption run.

`next_seq` and `sealed_through` are process-local. A second open after compaction is what C1 covers; that part was demonstrated with one process at a time.

## 10. V1 isolation

V1 capture paths (`l2_capture`, `pom-clob-capture`, applied migrations through `0070`) are not rewritten by the V2 crate. Empty replay sources and paths containing `l2_capture` still classify as `V1Only`. Mixing `l2_capture` with `V2_ONLY` or `capture_v2` is an error. The worker was not switched to V2.

Isolation is incomplete at build time. Uncommitted `backend/Cargo.toml` makes `pommarket` depend on `prototype/capture-v2`, and the uncommitted production Dockerfile copies that tree into the image build. Shipping that diff makes the backend image build fail without the prototype. It still does not start V2 capture.

`load_v2` is not called from `execute` except inside `v2_source`’s tests. `preflight` on `V2Only` skips the sentence that demands CLOB L2, then still looks up `catalog.markets` from the V1 catalog. A caller who passes `V2_ONLY` does not get V2 events, and can pass a check that used to require L2. That is an integration hole, not a silent retarget of existing L2 users. Existing callers that pass `l2_capture` stay on V1.

V2 can be dropped by not merging the path dependency and not mounting its directory. V1 data files are a different layout. The risk of mixed deployment is a backtest that skips the L2 check, not a writer that appends V2 rows into `dataset=l2_capture`.

## 11. Migration assessment

`0071_capture_v2_catalog.sql` is untracked and was not applied. It does not `ALTER` `clob_capture_*`. New tables: `capture_v2_sessions`, `capture_v2_tokens`, `capture_v2_files`, `capture_v2_gaps`, `capture_v2_trade_cursors`, `capture_v2_replay_pins`. Foreign keys: tokens → sessions, replay pins → files. No `ON DELETE`. Index: `(capture_date, shard, part_no)`. All creates are `IF NOT EXISTS`.

The file engine never inserts these rows. It does not need this migration to run. Applying it creates an empty parallel catalog that will drift from `catalog.jsonl`.

Rollback of an applied `0071`, if no other object depends on it, is `DROP TABLE` in dependency order: `capture_v2_replay_pins`, `capture_v2_trade_cursors`, `capture_v2_gaps`, `capture_v2_files`, `capture_v2_tokens`, `capture_v2_sessions`. There is no down migration in the tree. The repo’s rule is not to edit an applied migration; rollback would be a new migration. Nothing in `0071` deletes V1 rows. Checksums of `0044`–`0070` are untouched.

## 12. Test coverage and gaps

This audit did not re-run the capture-v2 suite, `forced_stop`, `cargo fmt`, `cargo check`, or `historical_backtest::v2_source`. The previous session reported lib 58 passed, `forced_stop` 2 passed, `v2_source` 2 passed, fmt and check exit 0. Those counts are prior results, not results from this review.

This review did run two isolated programs under `/tmp/capv2-audit-seq` (not in the repo):

1. After a shutdown that left a 0-byte WAL, a second `push` returned `ingest_seq=0`, `durable=true`. `checkpoint` while the sealer was held, then reopen: `recovered=0`, catalog ids `["first"]`.
2. Same setup without `checkpoint`. After drop, the WAL was still 637 bytes. Reopen: `recovered=0`, catalog ids `["first"]`.

| Gap | Priority |
| --- | --- |
| Reopen after compaction, ack one new event, drop the process, expect that event back | Critical. The failure is demonstrated and not in the suite |
| `execute` actually loading `catalog.jsonl` when classify returns `V2Only`, and still requiring L2 for everyone else | High |
| Two processes opening one directory | High |
| Open time and inode use with tens of thousands of seals | High, not measured |
| Real ENOSPC / EACCES | Medium |
| Bit-flipped WAL and bit-flipped `.seal.json` | Medium |
| Catalog line present, parquet deleted, WAL already compacted | Medium. Code says the event is gone and `load_events` errors |
| Id table past 2^21 keys | Medium |
| Cross-version `schema_version` refusal | Low |
| `0071` applied on a throwaway database and rolled back by a forward drop migration | Not tested. Do not use a production database |

## 13. Findings

### C1 — Critical. A fsynced event after restart is not recovered

- Files: `Wal::open` (`next_seq` from the last WAL record or 0), `recover` (skip when `ingest_seq <= sealed_through[shard]`), `Wal::compact` (same predicate).
- Evidence: demonstrated. `second_seq=0 durable=true`, WAL still 637 bytes, `recovered=0`, catalog `["first"]`.
- Impact: any reopen of a directory whose WAL was compacted (the normal end of `shutdown` and of `checkpoint`) will acknowledge new events as durable and then delete them from the recoverable set. Replay will not see them.
- Remediation: set the next sequence to one past the maximum of the durable WAL and every seal watermark. Add the regression test above. Do not compact a row that is not in a seal file, which is already the rule, but the rule is wrong once sequences restart.
- Demonstrated.

### H1 — High. V2 replay is not connected to execution

- Files: `v2_source::load_v2` (only referenced from its tests), `execute::preflight`.
- Evidence: repository search shows no other `load_v2` call. `V2Only` skips the L2 preflight error and then uses `catalog.markets` as before.
- Impact: an operator cannot replay a V2 capture through the historical backtest. A `V2_ONLY` source can skip a check that V1 users still hit, without reading V2 data.
- Remediation: call `load_v2` only on the explicit V2 arm, and keep the L2 requirement for every other classification. Add a test that a `V2_ONLY` preflight does not read `l2_capture`, and that empty sources still do.
- Code inspection.

### H2 — High. No single-writer lock on the capture directory

- Files: `Store::open`. No lock API in the crate.
- Evidence: search for flock / lock file found nothing.
- Impact: two processes can corrupt `ingest.wal`, reuse `part_no`, and interleave `catalog.jsonl`.
- Remediation: an exclusive `flock` or lock file taken in `open` and held until drop, plus a test that a second open fails.
- Code inspection.

### H3 — High. Seal file count grows with wall time, and open rereads every shard

- Files: `serve_seal` age trigger (5 s), `load_seals` (`hash_file` of every parquet), `catalog::reconcile`.
- Evidence: the final hour wrote 2,751 seal files. Hash-on-open is the `load_seals` loop. The monthly file count is an extrapolation, not a measurement.
- Impact: startup time and inode use become the limiter long before the 16 MiB payload cap does. `load_events` also materializes every event.
- Remediation: raise the row trigger so a busy shard does not seal every 5 s, or pack many seals into fewer files; do not hash every historical parquet on every open; paginate replay.
- File count measured. Cost of open on that tree not timed.

### M1 — Medium. The id cache is a fixed 2,097,152 slots

- File: `dedup.rs`, `DURABLE_SLOTS`.
- Evidence: the hour inserted ~1.27 million ids without a resize. The next million will resize.
- Impact: RSS steps up. The 93 MB plateau is the warm table, not a permanent ceiling.
- Remediation: document the cap, test past it, or segment the table so RSS stays a chosen bound.
- Code plus the hour’s accepted count.

### M2 — Medium. Two catalogs, and the database one is unused

- Files: `catalog.jsonl`, `0071_capture_v2_catalog.sql`.
- Evidence: the store never mentions the SQL tables. The migration was not applied.
- Impact: applying `0071` does not make replay or capture durable. Operators can think the database catalog is authoritative when the file log is.
- Remediation: keep `0071` unapplied until a writer exists, or generate it from `.seal.json` in one place.
- Code inspection.

### M3 — Medium. A seal whose parquet has disappeared does not protect the WAL row

- File: `load_seals` (`continue` when the parquet is missing).
- Evidence: watermark does not advance. If compaction already ran, the WAL row is gone and `load_events` errors on a catalog line that still names the file.
- Impact: deleting or losing a sealed parquet after compaction is unrecoverable. Open does not fail in `load_seals` for a missing file; it fails later if the hash mismatches.
- Remediation: if a seal file exists and the parquet does not, fail open instead of ignoring it, and do not have compacted the row until the catalog and the file are both present.
- Code inspection.

### L1 — Low. 128-bit FNV keys can theoretically collide

- File: `id_key` in `dedup.rs`.
- Evidence: two independent FNV-64 values. Not a cryptographic hash.
- Impact: a collision makes `contains` return true and `push` returns `Duplicate`, dropping a new id.
- Remediation: acceptable at current volume; use the stored id if a collision would be unacceptable.
- Theoretical.

## 14. Readiness

| Area | Status | Why |
| --- | --- | --- |
| A. Prototype correctness | BLOCKED | C1. A durable ack after restart is not recoverable. The hour never restarted. |
| B. Integration readiness | BLOCKED | H1 and the path dependency. V2 is not what backtest runs. GDSM and worker diffs must stay out of the V2 change set. |
| C. Migration readiness | PASS WITH CONDITIONS | `0071` is additive, unapplied, and unused. Do not apply it until a writer exists. Rollback is a new drop migration, not an in-place edit. |
| D. Operational readiness | BLOCKED | C1, H2, H3. No lock, restart loss, file-count growth. |
| E. Production deployment | BLOCKED | A, B, and D. Debug hour metrics are not a capacity proof. |

## 15. Recommended integration sequence

1. Fix sequence assignment so a new process continues past the highest seal watermark and the highest durable WAL sequence. Land a test that matches the `/tmp` demonstration: shutdown, push, drop without shutdown, reopen, event present.
2. Keep V2 opt-in. Wire `load_v2` into the V2 arm only. Leave empty sources and `l2_capture` on V1. Test that `V2_ONLY` does not read `l2_capture`.
3. Add a directory lock and a second-open test.
4. Decide seal sizing so a day of capture is not tens of thousands of files, and stop hashing every historical parquet on open.
5. Only then consider a database catalog. Do not apply `0071` as part of the sequence fix.
6. Split the git change. Do not merge GDSM, worker scan recovery, or the audit-test edit with the V2 crate.

## 16. Blockers and unresolved questions

Blockers: C1, H1, H2. H3 should be answered before a multi-day run, not necessarily before a corrected single-process prototype.

Unresolved, and not claimed either way:

- Power loss versus `fsync` and directory fsync (UNVERIFIED).
- Real disk-full and permission errors (UNVERIFIED).
- Open latency on the 2,751-file tree (not timed).
- Whether a second hour in-process would stay at 93 MB after the id table resizes (not run).
- Production image behavior of the uncommitted Dockerfile path copy (not built).

The one-hour RSS, WAL, and p99 figures remain valid for a single process that does not restart. They are not evidence that a restarted store keeps durable events.
