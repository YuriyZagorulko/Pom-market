---
name: historical-data-recording
description: >-
  Architecture, integrity rules, and agent guidance for POM Market Historical
  Data Recording: Capture Supervisor, CLOB WebSocket ingestion, Parquet segments,
  checkpoints, manifests, gaps, recovery, retention, replay modes, and data quality.
  Use before changing backend/clob_capture, capture_supervisor, historical_data,
  historical_backtest replay, historical_replay worker, capture compose/scripts,
  or packages/historical-data-ui recording surfaces.
---

# Historical Data Recording — POM Market

**Status (2026-12-10): V1 capture is permanently retired. Capture V2 is the only capture architecture and the sole system of record.** V1 data has been deleted. Never restore V1, recreate V1 data, add a V1 fallback, or add V1 compatibility. Deployment and activation: [docs/deployment/CAPTURE_V2_RELEASE.md](../../../docs/deployment/CAPTURE_V2_RELEASE.md).

## 0. Purpose and architectural philosophy (canonical: `AGENTS.md`)

> Canonical source: `AGENTS.md` → **“Capture V2 — purpose and architectural philosophy (canonical)”**. This section is the mandatory quick reference for every agent working on Capture V2/Historical Replay; it never overrides the canonical block.

**Purpose.** Capture V2 is an independent, long-lived system for collecting and storing historical Polymarket market data. It builds POM Market's own universal archive so Historical Replay can test GDSM and other strategies, compare algorithms and change parameters rapidly and reproducibly on the same recorded history — without waiting days or weeks for live events. It is universal research infrastructure, **not a component built for GDSM and not dependent on GDSM**.

**Independence from trading strategies.** Capture V2 works independently of GDSM, any other strategy and its configuration, open orders, positions, and any bot's current Universe. Never design Capture V2 to record only markets currently used by GDSM. Do not add dynamic GDSM → Capture V2 integration to manage the recorded market list. Capture V2 owns its market set — its own selected markets, selection criteria and collection settings — maintains it itself and keeps recording regardless of changes in trading strategies.

**Workflow.** Capture V2 independently selects and records a market set (e.g. 30/50/100 markets); recording continues whether or not a strategy uses them; Historical Replay replays the recorded history; GDSM or another strategy runs on it; the developer changes parameters and repeats on the same dataset; results are compared on identical market data.

**Universal archive.** The same archive serves GDSM, alternative strategies, limit-order placement algorithm comparisons, market behaviour/execution/adverse-selection research, parameter optimisation and repeated experiments. Archive and schema contain no strategy-specific assumptions.

**Data quality and replay realism.** Collect the most complete and accurate public Polymarket data available: order-book changes, available trade data, price changes, event timestamps, required market/token identifiers and event-sequence information. Historical Replay uses recorded data and keeps experiments reproducible. Never present simulation as exact reproduction of real trading: public data cannot reliably reconstruct other participants' queue, our exact queue position, or every detail of real execution. The limit-order execution model (delay, queue, cancels, partial fills) must be explicit, testable and conservative where possible; replay results must state historical-data and model limitations.

**Component boundaries.** Capture V2: collection, recording, integrity and storage; owns its recorded market set; no trading decisions; never places/cancels/executes orders. Historical Replay: replays recorded data, controls playback speed, provides the historical strategy-test environment and does not need a live market connection for already-recorded history. Trading strategies: use Replay for historical experiments, run independently of Capture V2 and never control its recording lifecycle.

**Architectural prohibitions.** Never bind Capture V2's market list to GDSM/any strategy Universe; never delete historical data because a market lost GDSM interest; never stop recording because a strategy closed a position or removed a market from its Universe; never depend on trading-worker state; never turn Capture V2 into a strategy component; never restore Capture V1 or add V1 compatibility (V1 is permanently retired; V2 is the sole recording/storage system); never degrade integrity, reliability or recoverability for Replay speed.

**Development question.** “Does this help create a high-quality universal historical archive and test different trading strategies quickly, reproducibly and realistically on it?” Priorities: (1) historical-data completeness/quality; (2) recording/recovery reliability; (3) efficient bulk storage; (4) long-period replay; (5) high Replay speed; (6) repeatable, comparable experiments; (7) realistic, verifiable execution model.

* **Recorder.** `pom-clob-capture` runs Capture V2 only (`prototype/capture-v2`, `capture-v2.2`). It writes under `<capture dir>/v2` after the HDD mount guard passes. There is no `CAPTURE_RECORDER` switch. The V1 subcommands `probe`, `rtds`, `data-api`, `polygon`, `retain` and `rollup` exit with an error. On the production HDD (mount guard on), recording refuses to start without a positive `CAPTURE_V2_MAX_BYTES`.
* **Durability telemetry.** Recorder status publishes fixed cumulative buckets for receive-to-accept, accepted-to-durable WAL, receive-to-durable WAL, and durable WAL-to-catalog availability. Bucket bounds and explicit sample loss counters are defined in `prototype/capture-v2/src/durability.rs`. WAL samples advance only after syncing the bytes and publishing the durable offset; Parquet samples observe successful catalog publication. Telemetry is independent of strategy state.
* **Store.** The authoritative V2 record is `.seal.json` plus the Parquet it names. `catalog.jsonl` is the reader index; compaction replaces it with one fsynced rename. `verified.jsonl` records hashes after they are computed. An open still hashes every seal, because a same-length rewrite would otherwise look unchanged.
* **Compaction.** Live seals close every 5 s per shard (`seal_max_age_ms`), so an uncompacted day is tens of thousands of parts (production 2026-12-13: ~2,100 an hour, ~18 rows each). `Config::production` starts a background maintenance thread inside the open `Store` (`capture-v2-maintenance`, nice 10, 16 MiB stack) that runs compaction and retention. Compaction never selects a seal the catalog does not yet name, and a second process cannot compact or write the directory until the writer drops the lock.
  * Policy (`compact::Schedule`): every closed 15-minute window of a shard (by the first row's receive time, 60 s grace) is merged into one part; once the UTC day has closed, that day's parts are merged again. A row is rewritten at most twice. A batch is capped at 25,000 rows (`compact_max_rows`, ~126 MiB peak measured) and 64 MiB of sources; a part with half the row cap is settled and is never planned again.
  * Locks: every catalog append and every compaction catalog replacement hold `catalog_lock`, so an append made during a batch is kept by the replacement. One batch at a time holds `maintenance`; retention runs under the same lock. Part numbers come from the writer's cursor, floored by every part file on disk.
  * Replaced sources are listed in `retired.jsonl` and deleted after `compact_retire_delay_secs` (1 hour in production), seal first, then parquet, so a replay that loaded the previous catalog can still open them. Reconcile never re-catalogues a retired path.
  * `Store::open` settles `compact.journal` before WAL recovery and before reconcile: `planned` is abandoned (output removed), `published`/`catalog` are finished. A `planned` output the catalog already names is finished only if its event ids equal the sources'.
  * Before a new batch writes `compact.journal`, compaction calls `statvfs` and refuses when free bytes are below `source_bytes * 3 + 64 MiB`. This is a preflight, not a reservation. A source that disappears before publication abandons the batch; a source whose hash no longer matches its seal fails the cycle and changes nothing.
  * Operator switches, read once at open (`Config::with_compaction_vars`): `CAPTURE_V2_COMPACT` (`off`/`0`/`false`/`no`/`disabled` turn it off, case-insensitive; unset means on), `CAPTURE_V2_COMPACT_WINDOW_SECS`, `CAPTURE_V2_COMPACT_INTERVAL_SECS`, `CAPTURE_V2_COMPACT_TARGET_MIB`, `CAPTURE_V2_COMPACT_MAX_ROWS`. A value that cannot be read keeps the default and is listed in `compaction.config_warnings`; it never stops recording. `Config::new` (library and tests) leaves compaction off; only `Config::production` turns it on. Counters are in `status.json` under `compaction`.
  * `Store::compact_open` (same thread) and `Store::compact_directory` (no writer) remain for tools and tests.
* **Part numbers.** `part-cursor.json` is fsynced before a live part or a compaction output is created, and the writer and `Store::compact_open` share it. A crash burns the reserved number. Compaction refuses to replace an existing parquet file.
* **Token-less events.** A missing or blank `token_id` uses `event::shard_key`, which keeps the event id, on append, WAL compaction and recovery.
* **When a seal counts as done.** A seal is not successful until the dedup generation log and `catalog.jsonl` are fsynced. `committed.ids` is no longer written (it is moved into the dedup index once at open). `persist_checkpoint` flushes the dedup batch before it writes `wal.ckpt`; open reads the ids of any seal that ends above `wal.ckpt` back into the index (`dedup_restored_ids`), because the async sealer can publish a part before the writer's dedup batch is on disk. If the catalog append fails, the seal returns an error and the watermark does not advance; the next open publishes the existing `.seal.json` once.
* **Gap markers.** A dropped socket writes one `gap` row per token that had a book on that connection (`collector::outage_markers`). Its raw payload carries the outage receive time (`received_us`) and a process-wide outage number (`outage_seq`), so every outage of a token has its own `event_id`. The same marker delivered twice is still one row. Before 2026-12-10 the payload had neither field, every outage of a token hashed to one id, and dedup kept only the first outage per token: tapes recorded before the fix understate outages.
* **Reconnects.** Socket reconnects run in batches of 32, with backoff capped at shift 5.
* **Recorder status (`<capture dir>/v2/status.json`, `capture_v2::status`).** The authoritative recorder state; every write is an atomic replace and the JSON is serialized with serde.
  * Phases: `starting` (store opening, socket not yet delivering), `running` (first market frame of the connection seen), `reconnecting`, `stopping` (stop requested, sealing accepted events), `stopped` (clean stop finished), `failed`, `disk_full`, `ingest_error`.
  * `updated_ms` is a heartbeat rewritten at least every 5 s while the recorder lives. A reader never trusts a live phase alone: `status::assess` reports `error` when the heartbeat is older than 45 s or the container is not running, and `degraded` when `running` has no market frame for 120 s. Operator states: `starting`, `running`, `stopping`, `stopped`, `error`, `degraded`.
  * The collector wakes every `collector::STOP_POLL` (500 ms) even on a quiet socket, so a stop is seen within about half a second; the binary polls SIGTERM every 200 ms. A clean stop records `stop_requested_ms`, `stopped_ms` and `shutdown_flush_ms`, and no directory walk runs while stopping (store size is refreshed at most every 60 s).
  * `pom-clob-capture` copies the file into `clob_capture_health` every 5 s (`clob_capture::health_from_v2_status`) and resets the row at session start, so V1-era counters do not survive. The write is an UPSERT: a full capture reset can delete the single row, and migration `0074` gives the worker the INSERT grant and policy to recreate it (rollback `docs/deployment/0074_clob_capture_health_insert_rollback.sql`). A reader that finds no row reports `Health::stopped()` instead of an API error. The supervisor `/status` reads the file directly (`capture.recorder`).
  * A recorder crash (SIGKILL, OOM, container recreate) leaves the last live phase in the file and writes no `gap` row: the WAL is recovered on the next open without duplicates, but the outage between the two sessions is not marked in the tape. Only an in-process socket drop writes gap markers.
* **Retention.** Sealed parts are retired only under `CAPTURE_V2_MAX_BYTES`, and never while `replay.active` holds a guard file of a live pid. It runs on the store's maintenance thread every cycle (connected or not), under `maintenance`, and is reported in `status.json` → `compaction.retention_*`.
  * Order: catalogued parts by `wal_seq_end` (oldest ingest first, across shards). Parts already retired are not counted as used, so a pass never deletes more because an earlier one is still waiting out the delay. Unpublished seals, a `planned` journal's sources and output, and orphan parquet files are counted but never chosen.
  * Steps (`compact::retain_within`): the paths go into `retired.jsonl` (intent), `retention.floor` is raised to their highest `wal_seq_end`, the catalog is republished without them (`catalog::publish_removal`, under `catalog_lock`), and the sweep deletes seal then parquet after the retire delay. A crash after the intent leaves the parts published (the sweep drops a path the catalog still names); a crash after the catalog is finished by the sweep; a parquet left without its seal is ignored by open and removed by the sweep.
  * A contiguous read (`Query::full`, and the backend replay without a time window) checks ingest-sequence continuity only above `retention.floor`: shards interleave, so a kept part can hold rows below the floor next to rows that were retired. Rows below the floor are still returned.
  * Before 2026-12-13 retention deleted only the parquet (seal and catalog row stayed, so open failed with "sealed parquet is missing" and readers hit a missing file), deleted in path order (holes in the sequence), and ran only after a socket error.
* **Dedup index (generations, 2026-12-13).** `dedup/generations.json` lists daily generations; each owns the ingest-sequence range `[first_seq, next first_seq)`, fixed when the first id of a new writer day (UTC, store clock) arrives. The last 7 days are **hot**: in memory (128-bit key + sealed flag per id) and in `dedup/gen-YYYYMMDD.log` (`V1` checksummed frames; a torn last frame is cut at open). Older days are **frozen** into `gen-YYYYMMDD.frozen` (sorted keys + CRC32); memory keeps only a blocked bloom filter (14 bits/key) and every 256th key, and a bloom match reads one block with `pread`. `push` checks the pending batch, every hot day and every frozen generation, so an id is a duplicate whatever its age or timestamps. Freeze order: frozen file (tmp, fsync, rename) → manifest → delete log. A frozen generation is **retired** only when every sequence it owns is below `retention.kept_from` (lowest `ingest_seq` of any parquet on disk, retired-but-unswept included; written by retention, lowered by the writer after any seal below it, re-measured only when the part holding the minimum is gone) and below every unsealed row; the manifest drops it first, then the file goes. A missing or corrupt generation is rebuilt at open from the `event_id`/`ingest_seq` of the parts in its range (`dedup_rebuilt_gens`). Legacy `dedup/log` and `committed.ids` are moved into the newest generation once, then deleted. `dedup_max_ids` (32 M) now caps hot ids only. Counters: `status.json` `dedup`. Never edit or delete files under `dedup/` by hand.
* **Replay.** Capture V2 is the only replay source (`historical_backtest::v2_source::classify`).
  * An empty source list means `<CLOB_CAPTURE_DATA_DIR>/v2`; `V2_ONLY:/path` selects another store.
  * An `l2_capture` (V1) source is refused, and so is any unknown source.
  * The worker runs `finish_v2_replay` → `run_gdsm_v2` → `run_gdsm` → `gdsm::step`, keeps the run lease fresh, and runs the replay on a blocking thread.
  * The production replay worker mounts the HDD read-only, so the `replay.active` guard cannot be written there. The replay then reports `retention_guard: false`, and a part deleted mid-run fails the run.
  * There is no V1 batch replay path.
  * Replay keeps book depth/history only for the selected run's token IDs; unrelated tokens retain only gap markers until their next snapshot, preserving gap-recovery counters. All event seconds and audit triggers remain in the tape. This is a replay-state optimisation and never changes Capture V2 selection or archive data. The current V2 worker still materializes the selected time range and its audit records; it is not memory-bounded by the streaming reader budget.
  * **Tick size.** A V2 `book` row carries the CLOB tick it was published with (`tick_size`), and `tick_size_change` rows carry the new one. `v2_source::to_replay` keeps both (`ReplayKind::Book { tick }`, `ReplayKind::TickSize`). The replay book takes a usable tick (`gdsm::valid_tick`) from a snapshot. A snapshot without one keeps the token's tick since its last gap, a gap clears it, and an unusable `tick_size_change` clears it. A token with no tick is passed to the engine with tick 0, which refuses to quote it. There is no 0.01 default on the V2 path (checkpoints restore an unusable tick as 0 as well).
  * **Row types.** `book`, `price_change` (side BUY = bid, SELL = ask), `last_trade_price` and `trade` (side SELL = taker sold), `tick_size_change` and `gap` are replay input. `best_bid_ask`, `new_market` and `market_resolved` are counted in `V2Replay.skipped_events` and never become book state. Any other type, or an unknown side, fails the run instead of being guessed.
* **Retired V1 archive operations.** `POST /historical-data/archive/purge` and `POST /historical-data/integrity/check` return 400. The V1 catalog walk and the integrity walk skip `v2/`.
* **Migration `0071`.** It creates `capture_v2_*` tables that no code reads. It stays outside the release chain (`backend/migrations-capture-v2/`) and is embedded only so databases that already applied it pass the checksum check. Never move it back, edit it or delete it. Applied migrations `0044`–`0064` (V1-era tables) also stay, because editing or removing an applied file breaks checksum startup.
* **Remaining V1 library code (inactive).** The V1 Parquet writer, drive and recovery (`clob_capture::{drive, recovery, parquet, logic, segment_lock, archive, audit, analytics, retention}`) are no longer reachable from any production entrypoint. The streaming tape readers (`historical_backtest::{streaming, merge_fanin, segment_stream}`) are also off the worker path: the worker replays through `capture_v2::catalog::read_range` (`run_gdsm_v2`). The **catalog adapter** (`historical_backtest::catalog`) and **`catalog_validation`** *are* production surfaces — replay discovery/listing and the replay preflight read the V2 catalog — so both understand Capture V2 parts (`ParquetSegmentFormat::CaptureV2`) and never read a V1 `catalog/index.json`. Shared types, the `clob_capture_*` settings, health and watchlist tables, and their tests still use the V1 writer. Remove the writer in a dedicated cleanup PR together with the V1 catalog views in the historical-data API and UI. Never re-enable them.

Do not build a compatibility layer that pretends a V1 tape is a V2 tape. A path under `capture_v2/` or `<capture dir>/v2` is the V2 tape.

Trade backfill (`capture-v2-backfill`) reads Data API v2 `/v2/trades` only. It does not open the market socket. A backfilled trade is `BACKFILLED`. It is not an L2 observation, and it must not be turned into a reconstructed book. Replay has two explicit modes, `Strict` and `Research`. Strict refuses a book-dependent decision when L2 is missing, gapped, or only `RECOVERED`. Research may continue and must mark the decision lower confidence. Neither mode claims a hypothetical order filled because a trade printed at that price.

The sections below describe the retired V1 system. They are kept as background for the shared supervisor, health, gap and watchlist parts that V2 still uses. They are not a reason to extend or re-enable V1.

**Companion doc (paths, APIs, on-disk layout):** [reference.md](./reference.md)

**Do not duplicate:** [docs/CAPTURE_SUPERVISOR.md](../../../docs/CAPTURE_SUPERVISOR.md), [docs/PRODUCTION_DEPLOYMENT.md](../../../docs/PRODUCTION_DEPLOYMENT.md) (§ HDD / capture), [docs/HISTORICAL_WATCHLIST_RETENTION.md](../../../docs/HISTORICAL_WATCHLIST_RETENTION.md).

**Related but separate product surfaces**

| Surface | Skill / doc |
|---------|-------------|
| GDSM paper + historical GDSM steps | `.cursor/skills/gdsm/SKILL.md` |
| Copy-trading Data API ingest checkpoints | Worker `data_api_ingest` — **not** CLOB capture |
| User market-data rollups / retention prefs | `market_data_*` modules |

---

## 1. Purpose — why we record

POM Market builds a **quality historical archive of real Polymarket market events** for strategy development and bot validation. This is **not** candle/OHLC backtesting on aggregated prices alone.

We preserve the **ordered sequence of real market events** (L2 books, level changes, trades, explicit gaps) so that **event-driven Historical Replay** can approximate what participants could see at each moment in time.

**Downstream uses**

1. Historical Replay (GDSM and related workers).
2. Paper trading calibration (indirect, via replay/backtest).
3. Strategy backtesting on event tapes.
4. Bot decision forensics (journal vs market state).
5. Order book behavior research.
6. Liquidity and volatility analysis.
7. Virtual fill / execution model checks.
8. Strategy version A/B on identical tapes.
9. Loss attribution and bug hunts.
10. Algorithm R&D and training material.

**Event-driven vs price-only:** Backtests that only see mids or candles **misrepresent** queue position, spread, stale books after outages, and gap boundaries. Replay must feed `historical_backtest::replay` → engine (`gdsm::step` for GDSM runs) with **timestamp-ordered events** and **gap rows** where data was missing.

---

## 2. System overview (components)

| Component | Binary / service | Role |
|-----------|------------------|------|
| Capture Supervisor | `pom-capture-supervisor` | Only component allowed to `docker compose up/stop` for `clob-capture`; HDD preflight; reconcile DB `supervisor_desired` |
| CLOB capture | `pom-clob-capture` | WebSocket ingest, Parquet writers, mount guard, DB health/gaps |
| API | `pom-api` | Historical Data HTTP, recording start/stop → supervisor client |
| Worker | `pom-worker` | Historical replay ticks, optional watchlist retention |
| Admin UI | `apps/admin` + `@pom/historical-data-ui` | Catalog, recording controls, quality, audit, events |
| Postgres | `clob_capture_*`, `historical_data_audit`, `capture_recording_events` | Desired state, health, gaps, audit |

**Compose split:** `docker-compose.prod.yml` does **not** include capture. Capture uses `docker-compose.capture.yml` (+ supervisor on host). See [docs/PRODUCTION_DEPLOYMENT.md](../../../docs/PRODUCTION_DEPLOYMENT.md).

---

## 3. Continuous recording principle (24/7)

Recording should run continuously and **resume automatically** after transient failures:

- Server power cycle / crash reboot.
- Network loss and restoration.
- Polymarket WebSocket drop, stall, or heartbeat timeout.
- Capture supervisor or capture container restart.
- Worker/API restarts (capture is separate process).
- Temporary HDD unavailability or Parquet write errors.

**Operator rule:** Routine recovery must **not** require manual intervention except misconfigured HDD, exhausted disk policy, or deliberate stop.

**Session continuity:** Do **not** start a new independent recording session when the previous session can be **safely resumed** from checkpoint, confirmed manifests, and open subscriptions (`desired_tokens` / watchlist). Startup always runs `reconcile_capture` on the data directory before the WebSocket loop.

---

## 4. Recovery mechanisms (required behavior)

### Server recovery

- After reboot: Capture Supervisor (`Restart=always` in `deploy/pom-capture-supervisor.service`) with `supervisor_desired = running` → `compose up` when HDD OK.
- **HDD before write:** UUID, mount point, ext4, marker `.pommarket_hdd_mounted` (`mount_guard.rs`, `scripts/clob-capture-hdd-check.sh`).
- Restore subscriptions from DB + `drive.rs` initial subscribe after reconnect.
- Restore writer position from `capture-checkpoint.json` + confirmed segment manifests.

### Store recovery after a capture upgrade

- A V2 store written by a capture build before the recorder/status fix (`7cd4fcf`, 2026-12-13) can hang a newer recorder at `detail=opening store` (`phase=starting`, stale heartbeat, supervisor `capture.recorder.state=error`) while its container runs. **Never delete the store.**
- Stop the supervisor and the capture container; rename `v2` to `v2-<old-build>-<UTC>`; create an empty `v2` owned by the capture user; start the container and then the supervisor. Verify `phase=running`, a fresh heartbeat and a new parquet. The old store remains for replay/investigation and is not the active store.
- The deploy's component table fails on a recorder error, so a hung recorder cannot be reported as a successful deploy.

### Network recovery

- Detect disconnect, heartbeat stall, peer close (`drive.rs`).
- Exponential backoff + **jitter** on reconnect.
- Resubscribe all target tokens; require fresh **book snapshots** after outage (`gap_all` / book reset semantics in `logic.rs`).
- **Never** treat “socket connected” without events as healthy — use heartbeat, `last_event_at`, subscription counts (`capture_supervisor::recording_phase`).

### Process recovery

- Supervisor reconcile detects container absent while desired `running` → start container.
- Single capture container per stack; no duplicate writers to same paths (`segment_lock`).
- Crash → `reconcile_capture` flags `unfinished_segment`, repairs checkpoint from last **confirmed** segment only.

### Storage recovery

- **Fail closed:** no fallback to root disk; `bind.create_host_path: false` in capture compose; mount guard aborts loop on storage loss.
- Unfinished `.parquet.tmp` / bad checksum → gap or quarantine, **not** catalogued as complete history.
- Manifests must match SHA256 of sealed Parquet before `confirmed`.

---

## 5. Data integrity (non-negotiable)

### 5.1 What the archive actually contains (measured, not declared)

Audited with `clob_capture::audit_dir` / `cargo run --example capture_audit -- <dir> [parts]`
on the read-only validation copy (`/tmp/gdsm-validation/archive`, 2,000 parts / 130,729 rows /
2 tokens / 471 sessions):

| Metric | Measured |
|---|---|
| `book` snapshots | 935 |
| `price_change` (aggregate level updates) | 127,967 |
| `last_trade_price` prints | **9** (≈0.007 %) |
| `best_bid_ask` | 20 |
| `tick_size_change` | 0 in sample |
| `gap` markers written by capture | 1,798 |
| duplicate fact keys | 0 |
| malformed rows (book without levels) | 0 |
| exchange-ts regressions (non-monotonic) | 932 |
| receive-vs-exchange skew | p50 **79.8 s**, p95 254 s, max 1,334 s |
| parts starting without a snapshot | 1,079 / 2,000 |

**Consequences that must never be forgotten:**

* Polymarket publishes **aggregated price-level** updates (`price_change` = absolute size at that
  price), not individual resting orders. There is **no public order id, no per-order queue
  position, no trader identity**. Exact queue reconstruction is therefore impossible; the engine
  uses `queue_ahead = best_bid().size` as a conservative proxy.
* **Trades are extremely sparse** (`last_trade_price` fires on price change, not per fill). A
  passive fill model cannot depend on prints alone; book-level disappearance is the primary
  observable. Any fill inferred without a print must stay labelled estimated.
* **Exchange timestamps are unreliable for ordering** (p50 skew ≈80 s, thousands of regressions).
  Ordering must use `receive_ordinal`/`received_at_us`; the replay sort key
  `(ts, ordinal, sha, row)` keeps determinism, and the audit exposes the regression count.
* A part that does not start with a `book` cannot be applied standalone — reconstruction needs the
  session-opening snapshot, otherwise the token must stay `AwaitingSnapshot` (no cross-gap book).

### 5.2 Integrity rules

| Rule | Implementation hint |
|------|-------------------|
| Confirmed data never silently dropped | Segments sealed only after fsync + manifest `confirmed: true` |
| Checkpoint never ahead of durable bytes | `advance_checkpoint` refuses unconfirmed / checksum mismatch |
| Manifest reflects real segment state | `seal_verified`, no `complete` if `gaps > 0` in segment |
| Completed Parquet must read back | `load_part` / SHA256 verify on catalog refresh |
| Incomplete files detected on startup | `reconcile_capture` → `unfinished_segment`, etc. |
| Dedup on ingest | `fact_keys` in manifests + drive dedup |
| Preserve exchange / receive timestamps | Parquet columns; replay sort key `(ts, ordinal, sha, row)` |
| Audit is read-only and reproducible | `clob_capture::audit_dir` (no socket, no write, no delete) |
| Preserve event order | `historical_backtest::sort_events` |
| Distinguish ORIGINAL vs BACKFILLED vs MISSING | WS L2 gaps: **MISSING** for outage window; archive datasets may backfill with provenance in manifest `backfill` field |

**Never** promote damaged or in-flight files to “full history.” **Never** fabricate order book updates to fill gaps.

---

## 6. Gap detection

Every material interruption must be **visible** in storage and/or DB:

- **Parquet** rows: `event_kind: "gap"` with reason detail.
- **DB:** `clob_capture_gaps` (session, condition, token, reason, `normalized_reason`, open/close times, recovery/backfill status).
- **On disk:** `capture-lifecycle.jsonl`, `capture-recovery.json` dedup journal.

**Canonical `normalized_reason` values** (`clob_capture::gap_reasons`):

`SERVER_RESTART`, `INTERNET_DISCONNECTED`, `WEBSOCKET_DISCONNECTED`, `HEARTBEAT_TIMEOUT`, `CAPTURE_PROCESS_CRASH`, `STORAGE_UNAVAILABLE`, `DISK_FULL`, `PARQUET_WRITE_ERROR`, `UNKNOWN_INTERRUPTION`.

If the root cause is unknown, use **`UNKNOWN_INTERRUPTION`** — do not invent labels.

**WebSocket L2:** Polymarket does not offer replay of missed L2 over the same socket path. Outage intervals remain **explicit gaps** (`unrecoverable_outage` in `recovery.rs`). Do not hide gaps or synthesize book events.

---

## 7. Backfill

Three provenance classes:

| Class | Meaning |
|-------|---------|
| **ORIGINAL** | Events observed during live capture session |
| **BACKFILLED** | Later ingestion (e.g. Data API / RTDS / Polygon archives under separate datasets) with manifest `backfill` metadata |
| **MISSING** | Interval documented but not recoverable (typical WS outage) |

Backfill rules:

- Keep original timestamps when the source provides them.
- Record provenance in manifest / archive schema.
- No duplicate `fact_keys`.
- Preserve total order where merged into replay tapes.
- **Do not** replace missing L2 updates with synthetic books.

---

## 8. Data quality

A Parquet file existing on disk does **not** imply backtest-ready quality.

Quality dimensions:

- Segment `confirmed`, manifest OK, SHA256 match.
- Per-market gap counts (DB + catalog).
- Open vs lifetime gaps (`open_gaps` vs `gap_count` in health — different meanings).
- Damaged / capturing segments excluded from catalog index.
- Missing post-gap snapshots (replay marks book unusable until new `book` event).
- Market-level retention caps (`HISTORICAL_WATCHLIST_RETENTION.md`).

**Partial usability:** One gap does not invalidate an entire month; ranges without gaps may still be **Strict Replay**-safe. Quality APIs and Admin UI should expose aggregates, not binary “all bad.”

---

## 9. Historical Replay

**Tape loading (production path):** the worker streams through `MergedReplayEvents` (`historical_backtest::streaming` + `merge_fanin` + `segment_stream`), one Parquet record batch at a time. `load_events` still exists for tests and legacy HTTP helpers, but it is **not** the worker path: it collects the whole tape in one `Vec`.

**Segment identity:** `segment_stream::segment_identity(path)` returns the seal SHA-256 from the segment manifest (or a hash of the path for unsealed/synthetic files). Event tie-breaking and resume cursors use it, so replay never has to read a segment to learn its identity.

### 9.1 Catalog Validation vs Integrity Check (mandatory split)

| Operation | Scope | Allowed | Forbidden |
|-----------|-------|---------|-----------|
| **Catalog Validation** (every replay, `historical_backtest::catalog_validation`) | Only the selected markets/tokens/time window | Directory + HDD check, catalog index, market/token presence, file existence, Parquet footer + required columns, manifest/time-range sanity | SHA-256 of segments, decoding rows, walking the whole archive, loading events into memory |
| **Check data integrity** (explicit, `historical_data::integrity`) | Whole archive | Walk every segment, streamed SHA-256, Parquet structure, seal comparison, stored per-file results | Running automatically on replay start |

**Replay discovery (catalog adapter):** `historical_backtest::catalog::load_catalog` builds replay segments from the **Capture V2 catalog** `<capture>/v2/catalog.jsonl` — the only source of new historical data. The retired V1 `catalog/index.json` is never read, written or used as a fallback, and a deleted V1 store cannot make discovery vanish.

* A row becomes a replay segment only when the named Parquet exists **and** its V2 seal `<part>.parquet.seal.json` exists. A deleted, half-published or unsealed part is never offered.
* Compaction replaces source rows with the merged output in the published catalog, so a part is listed once; a source is never offered next to its output.
* A malformed catalog line is skipped by `catalog::load`; it cannot break discovery of the remaining rows.
* `refresh_catalog` is a rebuild from the published catalog, so repeated refreshes are idempotent and discover new parts as soon as they are published.
* Market/token attribution comes from a **column projection of that part** (`condition_id`, `token_id`, `timestamp_received_us`, `event_type`, `capture_v2::replay::part_summary`), memoised per process by `(path, bytes, mtime, sha256)`. Payloads are not decoded and no store-wide scan is done, so a market filter selects only the parts that hold that market.

**Segment format:** `replay::parquet_segment_format` classifies a part as `Clob` (`connection_session_id`), `CaptureV2` (`event_id` + `ingest_seq` + `raw_payload`) or `Archive`. Capture V2 batches are decoded by `capture_v2::replay::events_from_batch` and converted with `v2_source::to_replay`; the event tie-break ordinal is the V2 `ingest_seq` and the row identity is `(segment sha, row index)`.

`refresh_catalog` reads each part's seal, file size/mtime and a column projection — never the payload and never a hash. It is **not** an integrity check. Seal hashes are trusted as the segment identity; verifying that the bytes still match is the integrity check's job.

Progress invariant: `historical_backtest::archive_hash_probe()` must stay at zero for a replay. Tests assert this.

When a segment cannot be opened or decoded during streaming, the error names the file, the requested markets and the time window (`StreamingSegmentReader::describe`), and the run fails instead of pretending the tape was complete.

**Book semantics:** `ReplayKind::Gap` clears book; trading logic must not use stale depth until a new `book` snapshot (`apply_book`, `TokenBook.gap` in `execute.rs`).

**Window start (warm-up):** a replay with `from_ms` rebuilds each selected token's book from the recording before the window (`execute::warm_books`, called from `run_gdsm_v2_with_limits`): the last full `book` row and every `price_change`, `tick_size_change` and `gap` after it, searched 1 h, then 6 h, then 24 h back for markets still without both books. Trades before the window are ignored; nothing is stepped, quoted or filled before `from_ms`, and no row from inside the window is read early. The warm books enter the latency history at `from_ms - 1`. A market without both books waits for its first snapshots inside the window. The warm-up rows are not part of the dataset identity or the event count.

**Quiet books:** a valid book that has not changed for longer than `book_stale_secs` is passed to the engine with `venue_confirmed_ts` set to the step's visible time, because the recording itself is the confirmation: every change of a subscribed book is on the tape and each reconnect writes a `gap` for every token that had a book. The engine then treats it exactly as live treats a REST-confirmed quiet book (resting bids kept, no new quotes). A `gap` still makes the book unusable until a new snapshot. Counters: `book_freshness.quiet_confirmed` (the old `stale` stays zero).

**Coverage diagnostics:** `HistoricalReport.initialization` (`ReplayInitialization`; flat copy in the run report as `initialization_summary` and in progress as `initialization`): `markets_total`, `markets_initialized`, `markets_without_initial_snapshot`, `markets_awaiting_snapshot`, `markets_with_valid_books` / `both_outcomes_initialized`, `warmup_lookback_secs`, `warmup_events`, `market_steps`, `usable_market_steps`, `effective_simulation_coverage`, `first_usable_ts`. A run in which no step had a usable book fails with `INSUFFICIENT DATA: …`; an empty result is never reported as a completed replay.

**Preflight and memory:** `v2_source::explain` (replay preflight and the ready fingerprint gate) reads catalog metadata only, never events. The replay worker and the API archive tasks call `historical_replay::release_retained_memory` (`malloc_trim`) after every job or scan, successful or not, so the RSS memory guard measures live memory and not the previous job's peak. Do not raise the memory budget or restart the worker to work around retention. Probe: `cargo run --release --example replay_memory_probe`. **Decision audit on disk:** the worker runs `run_gdsm_v2_with_limits(..., AuditStore::Disk)`: each step's decision envelope is appended to a temporary JSON-lines file (`historical_backtest::AuditSpool`, in the system temp directory, bounded by `GDSM_REPLAY_MAX_MERGE_TEMP_DISK_BYTES`, removed when the job ends in any way) and read back one step at a time while `gdsm_replay_decisions` is written. The job's peak memory therefore does not grow with the window (local probe, 30 markets × 1 h, 239,630 decisions: peak RSS 3,078 MiB with the audit in the heap, 72 MiB with the spool). `AuditStore::Memory` is for tests and the short synchronous backtest. Do not move the audit back into the heap and do not raise the memory budget instead. **Analytics series:** `historical_replay::report::AnalyticsBuilder` keeps one capital or inventory point per change (inventory per market), folds a risk event repeated on one market into one row with `repeats`, and caps every series (`MAX_SERIES_POINTS` 20,000, `MAX_EXECUTION_EVENTS` 50,000); `series_limits` in the analytics document reports seen and kept counts. One point per decision made a 30-market, 4-hour run build a 112 MB document and reach the worker's 1.5 GiB limit. Never store a per-decision series in the analytics document; every decision stays in `gdsm_replay_decisions`.

**Integrity modes** (`ReplayIntegrityMode`, API `replay_integrity_mode`):

| Mode | Behavior |
|------|----------|
| **Strict** | Abort if gap rows exist in selected window (catalog manifest gap counters) |
| **Gap-Aware** (default) | Replay available segments; clear book on gap; resume after snapshot |
| **Diagnostic** | Emphasize gap metrics / notes; minimal trading assumptions |

After any gap, simulation must **not** trade on pre-gap book state. Resume only after sufficient fresh market state (typically full L2 snapshot per token).

Incomplete tapes are valid for **analysis**, not for claiming uninterrupted live fidelity.

### 9.2 Check data integrity (explicit operation)

* **Queue:** `POST /api/v1/historical-data/integrity/check` (user or admin) → row in `historical_integrity_runs` with `status='queued'`. Idempotent while one is queued/running.
* **Execute:** `pom-historical-replay-worker` runs `historical_data::integrity::run_integrity_worker_loop` in its **own task**, claiming the row with a worker-scoped lease (`worker_id` + `locked_at`). API and UI never scan the archive inside a request.
* **Cancel:** `POST /api/v1/historical-data/integrity/{id}/cancel` sets `cancelled`; the scan sees it on its next heartbeat and stops.
* **Results:** `historical_integrity_files` (path PK, bytes, modified_ms, sha256, seal_sha256, status, error, detail, run_id, checked_at) plus run totals on `historical_integrity_runs`.
* **Reuse rule:** a stored row is reused only when **size and mtime still match** and its status is `ok`. Anything new or changed is hashed again; a leftover row for a purged file is deleted (`files_removed`). Existing rows never make a file "verified" on existence alone.
* **Statuses:** `queued|running|completed|completed_with_errors|failed|cancelled`; per file `ok|corrupt|unreadable|changed_since_seal|missing`.
* **Restart safety:** counters and file rows are persisted in batches (~100 files) and the lease is heartbeated every 2 s, so a restarted worker resumes and re-reads only files that still need it.
* **UI:** `Integrity` tab in `@pom/historical-data-ui` — button, live status/progress/heartbeat, last successful full check, verified bytes/files, pending (new/changed) files, and the problem-file table. A check is **never** started automatically by a replay.
* **Not used for replay gating:** replay uses Catalog Validation (§9.1). Integrity results are informational/operator-driven.

### 9.3 Replay honours stored integrity verdicts (metadata only)

Replay reads **only the stored verdict rows** for the segments it selected (`integrity::scoped_file_states` → one indexed query). It never hashes, never opens a file for this, and never runs a check.

| Stored status for a scoped segment | Replay behavior |
|---|---|
| `corrupt`, `unreadable`, `changed_since_seal` | **Refused** — run fails with file, market, status and detail (`ScopedIntegrityGate::failure`); the API `/preflight` reports the same blockers before launch |
| `ok` and `bytes`+`modified_ms` match the file | Counted as **verified** for this run |
| `ok` but size/mtime moved, or no row at all | Counted as **unverified**; replay proceeds (a full check is not a prerequisite) |
| Archive never checked | `integrity_archive_checked=false` in progress; replay proceeds |
| `missing` | Handled by Catalog Validation (file existence), not by the gate |

Progress exposes `integrity_verified_files`, `integrity_unverified_files`, `integrity_archive_checked` (preserved across batches by `merge_stored_progress`).

**Reuse guarantee (accuracy boundary).** Skipping an unchanged file is an **optimisation, not proof**: it compares `st_size` and `st_mtime` truncated to **milliseconds**. A rewrite that keeps both values inside the same millisecond is indistinguishable and can be reported as reused. The authoritative comparison is the seal SHA-256 recorded when the capture closed the segment; a later full check recomputes the hash and reports `changed_since_seal`. UI text must say “matched size + mtime”, never “cryptographically verified”.

Seal integrity on write: `PartWriter::close` fsyncs the temp file, reads the final bytes back, hashes them, renames, then `seal_segment` → `seal_verified` recomputes `file_sha256` on the renamed file and refuses to publish a manifest on mismatch. Archive datasets go through `seal_verified` the same way. So a manifest SHA-256 always describes the final on-disk Parquet content.


### 9.4 Run catalog: pagination, deletion and what a run owns

**Listing** — `GET /api/v1/historical-replay?page=&page_size=` returns `{ runs, pagination }`
(unchanged `runs` key for old clients). `page_size` ∈ {10, 25, 50, 100} (default 25), page ≥ 1.
Ordering is `created_at DESC, id DESC` (deterministic across identical requests) with
`LIMIT`/`OFFSET` plus a `COUNT(*)`, both inside one user-scoped transaction. Index
`gdsm_replay_runs_user_created_id` (migration `0070`) covers that order. A page beyond the end
returns an empty `runs` with an accurate `total_items`.

**Deletion** — `DELETE /api/v1/historical-replay/{id}` and `POST /api/v1/historical-replay/bulk-delete`
(`{ "ids": [...] }`, max **100** per request). Each run is deleted in its own transaction after a
`SELECT … FOR UPDATE` on the row:

| Status | Delete |
|---|---|
| `draft`, `completed`, `failed`, `stopped` | allowed |
| `ready`, `running`, `paused` | **409 conflict** (`replay is <status>; stop it before deleting`) — deletion never cancels a job |

**What a run owns (and only this):** `gdsm_replay_journal` and `gdsm_replay_decisions`
(`ON DELETE CASCADE`). `gdsm_strategy_experiment_variants.replay_run_id` is `ON DELETE SET NULL`,
so a Strategy Lab variant survives with a null link.

**What a run never owns — must never be deleted with it:**

* Historical Capture segments, Parquet files, manifests and datasets (read-only inputs referenced
  by absolute paths in the run `config`; shared by many runs and strategies).
* `historical_integrity_runs` / `historical_integrity_files` (they describe the archive).
* Anything belonging to another user or strategy.

Replay writes **no run-specific files** (the module only reads `/proc/self/statm`), so deletion
performs **no filesystem cleanup at all** — that is why no cleanup outbox exists. If a future
change introduces per-run artifacts, it must add an ownership table plus a retryable cleanup
record before the delete is exposed.

Bulk deletion reports `deleted`, `rejected[{id, reason, status, message}]` (reasons:
`invalid_id`, `not_found`, `active`, `delete_failed`), `invalid`, `duplicates`. Duplicate ids are
collapsed, invalid UUIDs are reported instead of skipped, and repeating a request is safe
(already-deleted ids come back as `not_found`).

### 9.5 Worker reliability rules (lease runtime, queue admission, finalization memory)

These rules are load-bearing; violating them reintroduces real production defects.

* **The lease heartbeat must own its DB connection.** `RunLease` keeps the lease fresh from a
  dedicated OS thread with its **own** `current_thread` runtime. A tokio `TcpStream` is bound to the
  reactor that created it, so a pooled connection created by the main runtime must never be used
  from that thread: the readiness wakeup goes to the wrong driver and a **later borrower of that
  connection waits forever** for a reply the server already sent (observed as an `idle in
  transaction` connection, 0 % CPU, `futex_wait`, restart required). The thread therefore opens a
  single-connection pool on `WORKER_DATABASE_URL` inside its own runtime and sets
  `statement_timeout` so a stuck beat errors instead of parking. The batch never waits on the
  heartbeat: `RunLease::shutdown` is bounded (detach after 500 ms, never an unbounded `join`).
* **Admission counts running jobs only.** `GDSM_REPLAY_MAX_CONCURRENT_JOBS` limits *live
  `running`* jobs (`status='running'` with a lease refreshed inside `lock_stale_secs`) owned by
  **other** workers. Queued `ready` jobs never consume a slot, a worker's own batch continuation
  does not block its next claim, and an expired lease is reclaimable (a crashed worker cannot leak
  a slot). `store::claim_run` performs admission + claim in **one transaction** guarded by
  `pg_advisory_xact_lock(hashtext('gdsm-replay-admission'))`, then claims FIFO
  (`ORDER BY created_at, id`) with `FOR UPDATE SKIP LOCKED`. Never split capacity check from claim.
* **A batch continuation keeps ownership.** A `running` checkpoint (`persist_replay_batch`) keeps
  `worker_id`/`locked_at`; only `paused`/`stopped` release the run. The worker re-claims its own row
  (`worker_id = $1`) on the next tick. Fenced writes (`touch_lock`, `update_running_progress`)
  return `LEASE_LOST_ERROR` instead of silently succeeding when the worker no longer owns the run.
* **Finalization streams decisions.** Never materialize every decision payload to build the audit
  summary/analytics (`list_all_decisions_worker` did: ~4.7 GiB at 13 markets × 6 h). Page with
  `list_decisions_page_worker` (keyset on `(step_index, decision_id)`) and feed `SummaryBuilder` /
  `AnalyticsBuilder` incrementally. Measured peak with streaming: ~0.8 GiB execution, ~1.31 GiB
  including the 52 MB analytics document, inside a 3 GiB budget.

---

---

## 10. Retention and storage (principles)

- Record on **dedicated HDD** bind; production UUID/mount in env — see deployment docs (not fixed in this skill).
- Mount guard + supervisor HDD check before start.
- Free space: `disk_warning` / stall handling in capture health.
- Retention: per-market `max_storage_bytes`, `retention_days` on watchlist; worker opt-in env — see [docs/HISTORICAL_WATCHLIST_RETENTION.md](../../../docs/HISTORICAL_WATCHLIST_RETENTION.md).
- Never delete `capturing` segments during retention.
- Deletes go through retention executor + locks; audit `clob_capture_retention_runs`.

**Deployment-specific** retention days and disk size are **operator configuration**, not hardcoded product constants.

---

## 11. Monitoring and Admin UI

**Admin-facing statuses** (`admin_recording_status` / phase gating):

`recording_active`, `reconnecting`, `recovering`, `recording_degraded`, `storage_unavailable`, `recording_interrupted`, `recording_failed`, `stopped`, `starting`, `connecting`.

**Operators need:**

- When recording stopped and why.
- Interruption duration (gap rows, `duration_ms` on events when known).
- Affected markets/tokens.
- Whether capture resumed.
- Whether backfill is possible (usually **no** for WS gaps).

**Durable event trail:** `capture_recording_events`, `historical_data_audit`, `GET /api/v1/historical-data/recording/events`, gaps table — not logs alone.

---

## 12. Agent rules (mandatory)

Before changing capture/recording/replay:

0. Follow §0 and the canonical block in `AGENTS.md`: Capture V2 is an independent universal historical archive — never bind its market list to GDSM/any strategy Universe, never stop/delete recording because of strategy state, never add GDSM → Capture V2 watchlist management, never restore V1.
1. Read this skill and [reference.md](./reference.md); scan related modules and tests.
2. Prefer extending existing supervisor, drive, recovery, and store paths.
3. Do **not** add parallel collectors without product approval.
4. Do **not** break Parquet schema, manifest JSON, or checkpoint format without migration + catalog version notes.
5. Preserve timestamps and provenance fields.
6. Do **not** hide gaps or downgrade interrupted periods to complete segments.
7. Do **not** present partial tapes as gap-free in UI or reports.
8. Do **not** change production deploy/HDD/Coolify without explicit user request (see **`.cursor/skills/pom-market/SKILL.md`** for canonical Git/CI/recovery policy).
9. Do **not** run destructive tests against production HDD or live capture dirs.
10. Add tests for new recovery or gap behavior (`capture_fault_tolerance`, `clob_capture::recovery` tests, supervisor unit tests).
11. Document format changes in this skill’s **Change Log** and deployment docs when behavior changes.
12. Verify Historical Replay / `run_gdsm_with_records` still respects gap → snapshot rules.

**Migrations:** Only `backend/migrations/00NN_*.sql`; never edit applied SQL.

**Trading safety:** Capture does not place orders; `CONFIRM_LIVE_TRADING` stays off in capture compose.

---

## 13. Testing expectations

| Area | Where |
|------|--------|
| Parquet seal / checkpoint | `clob_capture::recovery`, `parquet` tests |
| WebSocket reconnect / gap | `clob_capture::drive` tests |
| Supervisor phase gating | `tests/capture_supervisor_unit.rs` |
| Fault tolerance regression | `tests/capture_fault_tolerance.rs` |
| Replay gaps / resume | `historical_backtest::execute` tests |
| Recording API + supervisor mocks | `tests/historical_data_recording_api.rs` |

Use temp dirs for Parquet corruption tests — **never** prod mount paths.

---

## 14. Self-healing and fault tolerance

### Capture Supervisor (`pom-capture-supervisor`)

- **Never exits** on transient PostgreSQL pool timeouts: `resilience::wait_for_supervisor_pool` retries with exponential backoff + jitter (`CAPTURE_SUPERVISOR_DB_RETRY_MAX_SECS`, default 60s cap).
- **Periodic reconcile** every `CAPTURE_SUPERVISOR_RECONCILE_SECONDS` (default 30): desired state vs Docker + HDD preflight. Serialized via `docker_guard` mutex (no concurrent compose). A running container whose `v2/status.json` assesses as `error` (stale heartbeat or a failed recorder) is restarted with `compose stop` + `compose up`, at most once per 300 s (`RECORDER_RESTART_BACKOFF_SECS`); the timestamp lives on `clob_capture_settings.supervisor_last_restart_at` and is written by `capture_supervisor_note_restart()` (migration `0075`, worker role only; rollback `docs/deployment/0075_capture_supervisor_restart_rollback.sql`). Data files are never touched by a restart.
- **Startup reconcile** runs immediately in background on supervisor boot (same path as periodic).
- **`GET /health`**: supervisor process ok + DB ping + last reconcile stage/error.
- **`GET /status`** (Bearer token, constant-time compare): supervisor DB fields, container state, HDD check, `capture.recorder` from `v2/status.json` plus container state, `capture.database_health` (the `clob_capture_health` copy), and `backend_image` with the expected config and manifest digests read from the repo `.env` on every request; `matched_by` names the digest the running image equals (containerd reports the manifest digest), `digest_mismatch` only when it equals neither. `/health` stays unauthenticated. `CAPTURE_SUPERVISOR_BIND` accepts a comma-separated list; a wildcard bind is warned about.
- **systemd** `Restart=always` on supervisor; capture container `restart: no` — only supervisor starts capture when HDD ok and `supervisor_desired=running`.
- **Database URL**: capture container → `@postgres:5432` on `pom-market_internal`; supervisor on host → stable host (`127.0.0.1` published Postgres or proxy), **never** `docker inspect` IP. See [docs/deployment/CAPTURE_POSTGRES_CONNECTIVITY.md](../../../docs/deployment/CAPTURE_POSTGRES_CONNECTIVITY.md). Optional `SUPERVISOR_DATABASE_URL` overrides `WORKER_DATABASE_URL`.
- **`ResilientDbPool`** (`db_resilience.rs`): supervisor, capture, API, and worker replace the sqlx pool on outage (fresh DNS/TCP). API/worker retry transient connect errors and return on authentication failures. Supervisor exposes `database.reconnects` on `/status` and `/health`.
- **Singleton lock**: `flock` plus PID. A dead PID (SIGKILL, no `Drop`) does not block the next supervisor start. A live supervisor still does.
- **Compose up**: production capture uses `--no-build --pull never`, `--project-directory`, and `--env-file` so `POM_BACKEND_IMAGE` is visible. HDD preflight still gates `up`. The dev compose file (`docker-compose.capture.dev.yml`) keeps its build path.

### CLOB capture process (`pom-clob-capture`)

- **Mount guard** (`CLOB_CAPTURE_MOUNT_GUARD=1`): refuse writing off-HDD; `storage_unavailable` stops drive.
- **Startup `reconcile_capture`** once per process and again after each drive loop iteration; passed into `run_drive` via `startup_recovery` so drive does not reconcile twice per session.
- **Fast reconcile**: confirmed segments verify manifest SHA256 only; full Parquet decode only when `CLOB_CAPTURE_RECONCILE_DECODE=1`.
- **WebSocket recovery**: bounded queue backpressure → gap → reconnect with backoff inside `run_drive` (no second supervisor).
- **Disk metering**: `directory_bytes` cached ~2s (not per frame) to reduce HDD latency on large archives.
- **DB outage**: `CLOB_CAPTURE_DB_*` env (retry/acquire/max) + worker tx retries; Parquet on HDD unchanged during transient Postgres loss.
- **Health levels** (DB `clob_capture_health` + gate): process/container (supervisor), connection (`connection_status`, heartbeat), data (`events_persisted`, `parquet_bytes`, segment closes via `remember_closed`).

### Automatic recovery vs backfill

| Mechanism | Scope |
|-----------|--------|
| Reconnect + resubscribe + gap rows | Live WS outage; **not** historical L2 backfill |
| `reconcile_capture` | On-disk integrity; unfinished `.tmp` → gap, never promoted |
| Supervisor compose up | Container absent while desired running |

---

## 15. Known limitations (target vs current)

| Topic | Current behavior |
|-------|------------------|
| WS L2 backfill | **Not available** — gaps stay explicit |
| Prod capture autostart without supervisor | `restart: no` on capture service — supervisor or manual `clob-capture-up.sh` required |
| Dual ops paths | Legacy shell up vs supervisor — avoid fighting `supervisor_desired` |
| Recording events coverage | DB events from supervisor/API; not every drive lifecycle line mirrored yet |
| Archive backfill datasets | Separate from CLOB socket; provenance via archive manifests |
| Catalog gap gating | `MarketEntry.gaps` counts gap rows that carry a condition id (the launch gate); gaps sealed without a condition (CLOB capture) are reported as `MarketEntry.manifest_gaps` and drive strict-mode blocking, but do not change `backtest_ready` |
| Legacy manifests without `books`/`trades` | L2 readiness for CLOB segments assumes `rows - gaps` book-backed rows when a manifest predates the per-kind counters |
| Integrity results vs replay | Replay reads stored verdicts only (§9.3) to refuse known-damaged segments; it never hashes or re-checks, and an unchecked archive still replays |
| Reuse accuracy | A rewrite that preserves both size and millisecond mtime is not detected by the reuse check; the seal hash comparison in a later full check is authoritative |

When implementing new fault-tolerance features, update this table and the Change Log.

---

## Change Log

| Date | Change | Reason |
|------|--------|--------|
| 2026-12-19 | A socket failure that ends a reconnect batch after a stop was requested is a clean stop (`service::socket_error_outcome`): the recorder ends `stopped`, not `failed` | The collector reports an exhausted batch without looking at the stop flag, so a stop that arrived during a failing batch ended the recorder with an error (CI flake of the reconnect tests) |
| 2026-12-15 | Replay retains book depth only for selected tokens and minimal unrelated gap markers; event steps and gap accounting remain unchanged. Avoided redundant full-tape copies, but the V2 path still materializes the time range and is not covered by the streaming budget | A joint test showed excessive Replay worker memory; preserve archive independence while reducing unnecessary runtime state |
| 2026-12-14 | Added §0 canonical purpose/architectural philosophy: Capture V2 is an independent universal historical Polymarket archive, not a GDSM component; market set is owned by Capture V2, never bound to GDSM/strategy Universe; V1 permanently retired; execution model must be explicit/testable/conservative; reference on-disk layout updated to Capture V2 | Align all agent skills with the owner-defined Capture V2 purpose and prevent strategy-coupled capture design or V1 revival |
| 2026-12-13 | Dedup index split into daily generations: 7 hot days in memory, older days frozen to sorted key files with bloom + fence in memory, retired only below `retention.kept_from`; corrupt or missing generations rebuilt from parts; `committed.ids` retired (migrated once); ids of seals above `wal.ckpt` re-read at open; torn log frames cut at open | All ids were kept in memory and on disk forever (the 32 M cap was reached in about a month), and a torn dedup frame hid every frame appended after it at the next open |
| 2026-12-13 | Retention retires parts through the catalog (intent in `retired.jsonl`, `retention.floor`, catalog republished, deferred delete of seal then parquet), ordered by ingest sequence, on the maintenance thread; contiguous reads check continuity above the floor. `dedup::IdIndex::is_sealed` answers from memory. Compaction env values are case-insensitive and a bad value is reported in `compaction.config_warnings` | Retention left seals and catalog rows for deleted parquet (open failed after the budget was reached), cut holes in the sequence, and ran only after socket errors. `is_sealed` rescanned the whole dedup log on bloom matches, which become near-certain after about a day of production ids |
| 2026-12-13 | Background compaction in the recorder: 15-minute window and closed-day merges on a thread inside the open store, `catalog_lock`/`maintenance` locks, row-capped batches, deferred deletion of replaced sources (`retired.jsonl`), journal settled before WAL recovery, part floor from disk, `compaction` counters in `status.json` | Compaction existed only as `compact_open` on the ingest thread and was never called by the recorder; production wrote ~50,000 parts a day. Open-time WAL recovery could take the part number a `planned` journal had reserved, and readers could lose a source between catalog load and open |
| 2026-12-13 | `status.json` lifecycle (`starting` → `running` → `stopping` → `stopped`, 5 s heartbeat, serde JSON, `status::assess`); stop seen within 500 ms on a quiet socket; DB health mirrored from `status.json`; API `recording_state` (six states); supervisor `/status` behind the token, recorder state from `status.json`, release digests read fresh from `.env` and matched by config or manifest digest; `POM_BACKEND_IMAGE` from `.env` before the process env; multi-address bind | `status.json` stayed `starting` for a whole session, the UI showed Stopped while recording (health written once per session, V1 counters), `/status` reported `digest_mismatch` for the right image on the containerd store, a stale supervisor env named the previous release, and a stop could wait up to the 30 s socket read timeout |
| 2026-12-10 | V2 replay keeps each token's recorded tick (book rows, `tick_size_change`) and never assumes 0.01; a missing or unusable tick fails closed (no quotes). `last_trade_price` is replayed as a print, `price_change` SELL is an ask level, `best_bid_ask`/lifecycle rows are counted and skipped, unknown types or sides fail | Replay priced every market on a 0.01 grid, rejected real tapes containing `last_trade_price`/`best_bid_ask`/`tick_size_change`, and read SELL levels as bids |
| 2026-12-10 | Gap markers carry `received_us` and `outage_seq`; every outage of a token gets its own event id. Regression tests cover repeated, simultaneous and duplicate-delivered outages, socket reconnects, dedup after reopen, compaction and V2 replay | Repeated outages of the same token were rejected as duplicates and vanished from the record |
| 2026-12-10 | V1 permanently retired. `pom-clob-capture` is V2-only. The V1 subcommands and compose collectors are removed. Replay refuses `l2_capture` and defaults to the V2 store, and there is no V1 batch path. V2 replay holds the run lease and runs on a blocking thread. Production recording requires `CAPTURE_V2_MAX_BYTES`. The V1 purge and integrity-check endpoints are retired. V1 walks skip `v2/`. 0071 is documented as unused (out of chain) | Owner decision: V2 is the sole system of record, with no V1 fallback |
| 2026-12-08 | Part numbers are reserved in `part-cursor.json` before a file is created. Token-less events shard by event id on every path. Sealed ids are loaded from `committed.ids`. A catalog append failure fails the seal. `CAPTURE_RECORDER=v2` records under `<capture>/v2`; production compose stays `v1` | Compaction could reuse the writer's next part, a token-less gap could be dropped by another shard's watermark, the dedup tail and `committed.ids` did not survive restart, and a failed catalog append was ignored |
| 2026-12-08 | The next capture compose selects V2. Reconnects are batches of 32, not `u32::MAX`. An active replay writes `replay.active` and retention will not delete sealed parts while that directory has a guard file | The production file still started V1, a refused socket could spin without a bounded batch, and retention did not know a replay was reading the store |
| 2026-12-08 | After a dropped socket the recorder subscribes again and the next market event is durable. `status.json` records phase, reconnects, last event, last durable sequence, WAL and dedup backlog, free and used bytes, retention, and whether a live replay pid holds the store. A database outage keeps the current subscription. `replay.active` counts only a pid that is still alive. Migration `0071` is additive; a binary that does not contain it fails startup with `VersionMissing` until that ledger row is removed. The `capture_v2_*` and `clob_capture_*` tables stay | Reconnect tests stopped at the socket, a database error was treated as an empty watchlist, a dead replay pid blocked retention, and booting a pre-0071 binary after `0071` is applied refuses to start |
| 2026-12-06 | Replay catalog management (§9.4): server-side pagination (`page`/`page_size`, `pagination` block, index `0070`), `DELETE /api/v1/historical-replay/{id}`, `POST /api/v1/historical-replay/bulk-delete` (max 100, per-run transactions, structured rejections), active-run protection (`ready`/`running`/`paused` → 409), and the explicit "a run owns only its journal + decisions" rule | Replay runs accumulated forever (no delete endpoint) and the list was capped at a hard-coded `LIMIT 50` |
| 2025-12-01 | Initial skill | Agent source of truth for Historical Data Recording architecture and rules |
| 2025-12-02 | Self-healing supervisor + fast reconcile | PG retry, status health, single drive reconcile, disk cache |
| 2025-12-03 | Capture scope vs copy strategies | `desired_tokens()` is watchlist-only; `strategy_market_tokens()` for catalog; `sync_subscriptions` filters out of scope; Historical Markets API `scope=watchlist\|archive\|all` (default watchlist) |
| 2026-12-04 | Production reliability | Stale supervisor PID lock is reclaimed. Production `compose up` is `--no-build --pull never` and forwards `POM_BACKEND_IMAGE`. API and worker use `ResilientDbPool`. HDD preflight still blocks capture start. |
| 2026-12-06 | Replay no longer catalogs/hashes the HDD archive | `refresh_catalog` is metadata-only (manifest + path layout, no Parquet decode, no SHA-256); `segment_identity` replaces `file_sha256` for event tie-breaking, tape fingerprints and cursors; replay runs an explicit, scoped **Catalog Validation** stage with heartbeat/progress/cancel; the archive-wide **Check data integrity** operation, its tables, worker task, API and UI were added. |
| 2026-12-06 | Replay honours stored integrity verdicts | Scoped query of `historical_integrity_files` blocks `corrupt`/`unreadable`/`changed_since_seal` segments (worker + `/preflight`), counts `ok`-with-matching-metadata as verified, and never requires a full check. Reuse is documented as a size+mtime optimisation, not a cryptographic guarantee. |