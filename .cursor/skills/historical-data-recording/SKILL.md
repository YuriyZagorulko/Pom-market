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

**Status:** Live CLOB L2 collection is **production-oriented** on a **dedicated HDD**, orchestrated by **Capture Supervisor**. Historical Replay and GDSM backtests **consume** the archive; they do not replace capture.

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

| Rule | Implementation hint |
|------|-------------------|
| Confirmed data never silently dropped | Segments sealed only after fsync + manifest `confirmed: true` |
| Checkpoint never ahead of durable bytes | `advance_checkpoint` refuses unconfirmed / checksum mismatch |
| Manifest reflects real segment state | `seal_verified`, no `complete` if `gaps > 0` in segment |
| Completed Parquet must read back | `load_part` / SHA256 verify on catalog refresh |
| Incomplete files detected on startup | `reconcile_capture` → `unfinished_segment`, etc. |
| Dedup on ingest | `fact_keys` in manifests + drive dedup |
| Preserve exchange / receive timestamps | Parquet columns; replay sort key `(ts, ordinal, sha, row)` |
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

**Tape loading:** `historical_backtest::load_events` walks confirmed Parquet under `CLOB_CAPTURE_DATA_DIR`.

**Book semantics:** `ReplayKind::Gap` clears book; trading logic must not use stale depth until a new `book` snapshot (`apply_book`, `TokenBook.gap` in `execute.rs`).

**Integrity modes** (`ReplayIntegrityMode`, API `replay_integrity_mode`):

| Mode | Behavior |
|------|----------|
| **Strict** | Abort if gap rows exist in selected window |
| **Gap-Aware** (default) | Replay available segments; clear book on gap; resume after snapshot |
| **Diagnostic** | Emphasize gap metrics / notes; minimal trading assumptions |

After any gap, simulation must **not** trade on pre-gap book state. Resume only after sufficient fresh market state (typically full L2 snapshot per token).

Incomplete tapes are valid for **analysis**, not for claiming uninterrupted live fidelity.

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
- **Periodic reconcile** every `CAPTURE_SUPERVISOR_RECONCILE_SECONDS` (default 30): desired state vs Docker + HDD preflight. Serialized via `docker_guard` mutex (no concurrent compose).
- **Startup reconcile** runs immediately in background on supervisor boot (same path as periodic).
- **`GET /health`**: supervisor process ok + DB ping + last reconcile stage/error.
- **`GET /status`**: supervisor DB fields, container state, HDD check, **`clob_capture_health` snapshot** (connection, subscriptions, events, detail JSON).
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

When implementing new fault-tolerance features, update this table and the Change Log.

---

## Change Log

| Date | Change | Reason |
|------|--------|--------|
| 2025-12-01 | Initial skill | Agent source of truth for Historical Data Recording architecture and rules |
| 2025-12-02 | Self-healing supervisor + fast reconcile | PG retry, status health, single drive reconcile, disk cache |
| 2025-12-03 | Capture scope vs copy strategies | `desired_tokens()` is watchlist-only; `strategy_market_tokens()` for catalog; `sync_subscriptions` filters out of scope; Historical Markets API `scope=watchlist\|archive\|all` (default watchlist) |
| 2026-12-04 | Production reliability | Stale supervisor PID lock is reclaimed. Production `compose up` is `--no-build --pull never` and forwards `POM_BACKEND_IMAGE`. API and worker use `ResilientDbPool`. HDD preflight still blocks capture start. |